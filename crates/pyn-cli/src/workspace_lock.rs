//! The lock a command holds while it changes a workspace, so that two at once do not undo each other's work. The system
//! lets go of it when the process ends, however it ends, so a killed command leaves nothing to clear.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};

use crate::workspace::Workspace;

/// How long a command waits for the one before it.
const WAIT: Duration = Duration::from_secs(1);
/// How long one waits that has already changed something on the server.
const LONG_WAIT: Duration = Duration::from_secs(30);
/// The age below which the lock file of a ref may be in use.
const LEFT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Alone,
    Shared,
}

type TryLock = fn(&File, Kind) -> std::result::Result<(), TryLockError>;

fn system(file: &File, kind: Kind) -> std::result::Result<(), TryLockError> {
    match kind {
        Kind::Alone => file.try_lock(),
        Kind::Shared => file.try_lock_shared(),
    }
}

/// A lock on a file; where the disk has no locks, one that exists only while it is held.
struct FileLock {
    file: Option<File>,
    made: Option<PathBuf>,
}

impl Drop for FileLock {
    fn drop(&mut self) {
        if let Some(made) = &self.made {
            let _ = std::fs::remove_file(made);
        }
    }
}

enum Attempt {
    Got(FileLock),
    Busy,
    /// Somebody has the file that stands in for a lock, or left it.
    BusyFile(PathBuf),
}

fn attempt(path: &Path, kind: Kind, try_lock: TryLock) -> Result<Attempt> {
    let locking = || format!("locking the workspace with {}", path.display());
    let file = (OpenOptions::new().read(true).write(true).create(true))
        .truncate(false)
        .open(path)
        .with_context(locking)?;
    match try_lock(&file, kind) {
        Ok(()) => {
            return Ok(Attempt::Got(FileLock {
                file: Some(file),
                made: None,
            }));
        }
        Err(TryLockError::WouldBlock) => return Ok(Attempt::Busy),
        Err(TryLockError::Error(e)) if e.kind() == ErrorKind::Interrupted => {
            return Ok(Attempt::Busy);
        }
        // A disk without locks, such as a network share whose lock service is off.
        Err(TryLockError::Error(_)) => {}
    }
    // Sharing only tells others what is running, which a file of one holder cannot.
    if kind == Kind::Shared {
        return Ok(Attempt::Got(FileLock {
            file: None,
            made: None,
        }));
    }
    let made = path.with_extension("lock.held");
    match OpenOptions::new().write(true).create_new(true).open(&made) {
        Ok(_) => Ok(Attempt::Got(FileLock {
            file: None,
            made: Some(made),
        })),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(Attempt::BusyFile(made)),
        // Windows refuses like this while a file that was just removed is still going.
        Err(e) if cfg!(windows) && e.kind() == ErrorKind::PermissionDenied => {
            Ok(Attempt::BusyFile(made))
        }
        Err(e) => Err(e).with_context(|| format!("locking the workspace with {}", made.display())),
    }
}

/// Locks `path`, waiting at most `wait`; `who` names the holder for the refusal.
fn lock(
    path: &Path,
    (kind, wait): (Kind, Duration),
    try_lock: TryLock,
    who: impl Fn() -> String,
) -> Result<FileLock> {
    let begun = Instant::now();
    loop {
        let busy = match attempt(path, kind, try_lock)? {
            Attempt::Got(lock) => return Ok(lock),
            Attempt::Busy => None,
            Attempt::BusyFile(made) => Some(made),
        };
        if begun.elapsed() >= wait {
            let after = "run the command again when it has ended";
            match busy {
                None => bail!("{} is changing this workspace; {after}", who()),
                Some(made) => bail!(
                    "{} is changing this workspace; {after}, or remove {} if it is not running any more",
                    who(),
                    made.display()
                ),
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

struct Held {
    _lock: FileLock,
    /// Names the holder for whoever is refused; a lock file cannot be read on Windows while it is held.
    holder: PathBuf,
}

impl Drop for Held {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.holder);
    }
}

#[derive(Default)]
struct Locks {
    workspace: Option<Held>,
    /// The lock of the store's refs: shared by fetch and push, which do not hold the workspace's.
    refs: Option<FileLock>,
}

static HELD: Mutex<Locks> = Mutex::new(Locks {
    workspace: None,
    refs: None,
});

fn held() -> MutexGuard<'static, Locks> {
    HELD.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether this process holds a workspace's lock.
pub fn holds() -> bool {
    held().workspace.is_some()
}

/// The refs are shared by every work tree of the repository, so their lock is too.
fn refs_lock_dir(ws: &Workspace) -> PathBuf {
    ws.shared_local().join("state")
}

fn refs_lock(ws: &Workspace) -> PathBuf {
    refs_lock_dir(ws).join("refs.lock")
}

/// Runs `run` holding the lock of the files that every work tree of the repository reads and writes in `state`.
pub fn shared_state<T>(ws: &Workspace, run: impl FnOnce() -> Result<T>) -> Result<T> {
    let dir = refs_lock_dir(ws);
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let who = || "another pyn command".to_string();
    let _held = lock(
        &dir.join("shared.lock"),
        (Kind::Alone, LONG_WAIT),
        system,
        who,
    )?;
    run()
}

/// Takes the workspace's lock until the process ends, or refuses and names the command that has it.
pub fn take(ws: &Workspace) -> Result<()> {
    take_within(ws, WAIT).context("nothing was changed")
}

/// [`take`] for a step that follows what is already `done`, such as a change on the server, and so waits longer.
pub fn take_after(ws: &Workspace, done: &'static str) -> Result<()> {
    take_within(ws, LONG_WAIT).context(done)
}

/// [`take_after`] for a change to the copy of a file that was just locked.
pub fn take_for_locked(ws: &Workspace) -> Result<()> {
    take_after(
        ws,
        "the lock on the file is taken, but the copy here was not brought up to date; run the command again",
    )
}

fn take_within(ws: &Workspace, wait: Duration) -> Result<()> {
    let mut held = held();
    if held.workspace.is_none() {
        held.workspace = Some(acquire(ws, wait, system)?);
        crate::new_files::begin(ws);
        crate::new_files::sweep(&ws.state_dir());
        crate::staging::Index::sweep(ws);
    }
    Ok(())
}

/// The lock of another work tree's workspace, for a command that changes that tree.
pub struct OtherHeld(#[allow(dead_code)] Held);

/// Takes the lock of `other`, or refuses and names the command that has it.
pub fn take_other(other: &Workspace) -> Result<OtherHeld> {
    let held = acquire(other, WAIT, system)
        .with_context(|| format!("the work tree at '{}' is busy", other.root.display()))?;
    Ok(OtherHeld(held))
}

/// Takes away the note of who holds the lock of `ws`, after a move that this process made with the lock held.
pub fn forget_holder(ws: &Workspace) {
    let _ = std::fs::remove_file(ws.state_dir().join("workspace.lock.holder"));
}

/// Says for the rest of the process that it writes refs of the store without the workspace's lock.
pub fn share_refs(ws: &Workspace) -> Result<()> {
    let lock = lock_refs(ws, Kind::Shared).context("nothing was changed")?;
    held().refs = Some(lock);
    Ok(())
}

/// [`take`] that also keeps fetches and pushes out, for a command that ends the workspace.
pub fn take_whole(ws: &Workspace) -> Result<()> {
    take(ws)?;
    let lock = lock_refs(ws, Kind::Alone).context("nothing was changed")?;
    held().refs = Some(lock);
    Ok(())
}

fn lock_refs(ws: &Workspace, kind: Kind) -> Result<FileLock> {
    let dir = refs_lock_dir(ws);
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let who = || "another pyn command".to_string();
    lock(&refs_lock(ws), (kind, WAIT), system, who)
}

pub fn release() {
    // A panic hook may get here while the locks are being taken.
    let mut locks = match HELD.try_lock() {
        Ok(locks) => locks,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return,
    };
    *locks = Locks::default();
    crate::new_files::end();
}

/// Ends the process as `std::process::exit` does, which runs no destructor, once the locks are let go of.
pub fn exit(code: i32) -> ! {
    release();
    std::process::exit(code)
}

/// Runs `run`, which may start other pyn commands here, without the lock and takes it again.
pub fn released<T>(ws: &Workspace, run: impl FnOnce() -> T) -> Result<T> {
    let had = held().workspace.take().is_some();
    let done = run();
    if had {
        take_after(ws, "`pyn rebase --continue` goes on with the rebase")?;
    }
    Ok(done)
}

/// Runs `run` with the lock if it can be had, and says whether; a command that did not have it lets go of it after.
pub fn briefly<T>(ws: &Workspace, run: impl FnOnce(bool) -> T) -> T {
    if held().workspace.is_some() {
        return run(true);
    }
    let alone = take_within(ws, WAIT).is_ok();
    let done = run(alone);
    held().workspace.take();
    done
}

fn acquire(ws: &Workspace, wait: Duration, try_lock: TryLock) -> Result<Held> {
    let dir = ws.state_dir();
    crate::platform::refuse_linked_state(&dir.join("workspace.lock"))?;
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let holder = dir.join("workspace.lock.holder");
    let who = || holder_name(&holder);
    let path = dir.join("workspace.lock");
    let lock = lock(&path, (Kind::Alone, wait), try_lock, who)?;
    if !path.exists() {
        bail!(
            "the work tree at {} was moved or removed meanwhile",
            ws.root.display()
        );
    }
    // The file is there only if its command was killed: it was written when that command began.
    let killed = std::fs::metadata(&holder).and_then(|m| m.modified()).ok();
    let _ = std::fs::remove_file(&holder);
    let command = crate::first_subcommand().unwrap_or_default();
    if let Ok(mut out) = (OpenOptions::new().write(true).create_new(true)).open(&holder) {
        let _ = writeln!(out, "{}\n{command}", std::process::id());
    }
    if let Some(began) = killed.filter(|_| lock.file.is_some()) {
        clear_ref_locks(ws, began, try_lock);
    }
    Ok(Held {
        _lock: lock,
        holder,
    })
}

fn holder_name(holder: &Path) -> String {
    let text = std::fs::read_to_string(holder).unwrap_or_default();
    let mut lines = text.lines();
    match (lines.next(), lines.next()) {
        (Some(id), Some(command)) if !command.is_empty() => {
            format!("`pyn {command}` (process {id})")
        }
        _ => "another pyn command".to_string(),
    }
}

/// Removes the lock files of refs that a command killed with the workspace's lock, held since `began`, left in the
/// store. With the workspace's lock and that of the refs, and none of another work tree's, no other command is
/// writing one.
fn clear_ref_locks(ws: &Workspace, began: SystemTime, try_lock: TryLock) {
    let Ok(Attempt::Got(_alone)) = attempt(&refs_lock(ws), Kind::Alone, try_lock) else {
        return;
    };
    let mut idle = Vec::new();
    for file in crate::work_trees::other_lock_files(ws) {
        if !file.exists() {
            continue;
        }
        match attempt(&file, Kind::Alone, try_lock) {
            Ok(Attempt::Got(lock)) => idle.push(lock),
            _ => return,
        }
    }
    let store = ws.store_path();
    let own = ws.head_dir();
    let mut young = Vec::new();
    for name in ["HEAD.lock", "packed-refs.lock", "config.lock"] {
        clear_if_left(&store.join(name), began, &mut young);
    }
    clear_if_left(&own.join("HEAD.lock"), began, &mut young);
    let mut folders = vec![store.join("refs"), store.join("logs"), own.join("logs")];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                folders.push(path);
            } else if path.extension().is_some_and(|e| e == "lock") {
                clear_if_left(&path, began, &mut young);
            }
        }
    }
    // A command killed just before this one left a lock too young to tell from a running one: wait, and clear it if
    // it is still the same file.
    if !young.is_empty() {
        std::thread::sleep(LEFT);
        for (lock, was) in young {
            let meta = std::fs::symlink_metadata(&lock);
            if meta.is_ok_and(|m| m.is_file() && m.modified().is_ok_and(|at| at == was)) {
                let _ = std::fs::remove_file(&lock);
            }
        }
    }
}

fn clear_if_left(lock: &Path, began: SystemTime, young: &mut Vec<(PathBuf, SystemTime)>) {
    let Ok(meta) = std::fs::symlink_metadata(lock) else {
        return;
    };
    let Some(at) = meta
        .modified()
        .ok()
        .filter(|at| meta.is_file() && *at >= began)
    else {
        return;
    };
    match at.elapsed() {
        Ok(age) if age >= LEFT => {
            let _ = std::fs::remove_file(lock);
        }
        _ => young.push((lock.to_owned(), at)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ws() -> (tempfile::TempDir, Workspace) {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::create(dir.path()).unwrap();
        (dir, ws)
    }

    fn now(ws: &Workspace, try_lock: TryLock) -> Result<Held> {
        acquire(ws, Duration::ZERO, try_lock)
    }

    #[test]
    fn a_second_holder_is_refused_until_the_first_lets_go() {
        let (_dir, ws) = ws();
        let first = now(&ws, system).unwrap();
        let refused = now(&ws, system).err().unwrap().to_string();
        assert!(refused.contains("changing this workspace"), "{refused}");
        drop(first);
        now(&ws, system).unwrap();
    }

    #[test]
    fn the_lock_file_is_opened_for_reading_too() {
        fn readable(mut f: &File, _: Kind) -> std::result::Result<(), TryLockError> {
            use std::io::Read;
            f.read(&mut [0u8; 1]).map(drop).map_err(TryLockError::Error)
        }
        let (_dir, ws) = ws();
        now(&ws, readable).unwrap();
    }

    #[test]
    fn a_disk_without_locks_gets_a_file_that_only_one_command_has() {
        fn no_locks(_: &File, _: Kind) -> std::result::Result<(), TryLockError> {
            #[cfg(target_os = "macos")]
            let enolck = 77;
            #[cfg(not(target_os = "macos"))]
            let enolck = 37;
            Err(TryLockError::Error(std::io::Error::from_raw_os_error(
                enolck,
            )))
        }
        let (_dir, ws) = ws();
        let first = now(&ws, no_locks).unwrap();
        let refused = now(&ws, no_locks).err().unwrap().to_string();
        let file = ws.state_dir().join("workspace.lock.held");
        assert!(refused.contains(file.to_str().unwrap()), "{refused}");
        drop(first);
        assert!(!file.exists());
        now(&ws, no_locks).unwrap();
    }

    #[test]
    fn the_refusal_names_the_command_and_its_process() {
        let (_dir, ws) = ws();
        let holder = ws.state_dir().join("h");
        assert_eq!(holder_name(&holder), "another pyn command");
        std::fs::write(&holder, "41\npull\n").unwrap();
        assert_eq!(holder_name(&holder), "`pyn pull` (process 41)");
    }

    #[test]
    fn only_ref_locks_that_the_killed_command_can_have_made_are_cleared() {
        let (_dir, ws) = ws();
        let heads = ws.store_path().join("refs/heads/topic");
        std::fs::create_dir_all(&heads).unwrap();
        let at = |path: &Path, secs: u64| {
            let when = SystemTime::now() - Duration::from_secs(secs);
            File::create(path).unwrap().set_modified(when).unwrap();
        };
        let [older, left, fresh] = ["a.lock", "b.lock", "c.lock"].map(|n| heads.join(n));
        at(&older, 60);
        at(&left, 10);
        at(&fresh, 0);
        let holder = ws.state_dir().join("workspace.lock.holder");
        drop(now(&ws, system).unwrap());
        assert!(left.exists(), "nothing was killed");

        // A fetch is running, and the lock may be its own.
        at(&holder, 30);
        let fetch = lock_refs(&ws, Kind::Shared).unwrap();
        drop(now(&ws, system).unwrap());
        assert!(left.exists());
        drop(fetch);

        at(&holder, 30);
        drop(now(&ws, system).unwrap());
        assert!(older.exists() && !left.exists());
        assert!(
            !fresh.exists(),
            "a lock left a moment ago is cleared once it stays"
        );
    }

    #[test]
    fn a_ref_lock_is_not_cleared_while_another_work_tree_runs_a_command() {
        let (dir, ws) = ws();
        let linked_root = dir.path().join("linked");
        let linked = Workspace::create(&linked_root).unwrap();
        let admin = ws.store_path().join("worktrees/linked");
        std::fs::create_dir_all(&admin).unwrap();
        let pointer = linked.dir.join("local_only/worktree");
        std::fs::write(admin.join("gitdir"), format!("{}\n", pointer.display())).unwrap();
        std::fs::write(&pointer, format!("gitdir: {}\n", admin.display())).unwrap();
        let heads = ws.store_path().join("refs/heads");
        std::fs::create_dir_all(&heads).unwrap();
        let lock = heads.join("busy.lock");
        let at = |secs: u64| {
            let when = SystemTime::now() - Duration::from_secs(secs);
            File::create(&lock).unwrap().set_modified(when).unwrap();
        };
        let holder = ws.state_dir().join("workspace.lock.holder");
        let killed = |at: SystemTime| {
            File::create(&holder).unwrap().set_modified(at).unwrap();
        };
        let long_ago = SystemTime::now() - Duration::from_secs(60);

        at(10);
        let running = now(&linked, system).unwrap();
        killed(long_ago);
        drop(now(&ws, system).unwrap());
        assert!(lock.exists(), "the other tree may be writing it");
        drop(running);

        killed(long_ago);
        drop(now(&ws, system).unwrap());
        assert!(!lock.exists());
    }
}
