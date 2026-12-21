//! The `.pyn-new-<process>-<n>` files a command writes beside a file before it renames them. Each command lists them in
//! a journal of its tree that it keeps locked, so the next command that changes the tree finds what a killed one left
//! without walking the tree: a journal nobody holds any more belongs to a process that is gone, whatever its id is now.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use crate::workspace::Workspace;

/// How old a journal on a disk without locks must be before its owner counts as gone.
const ABANDONED: Duration = Duration::from_secs(24 * 3600);

struct Journal {
    root: PathBuf,
    dir: PathBuf,
    own: Option<(PathBuf, File)>,
}

#[derive(Default)]
struct Journals {
    all: Vec<Journal>,
    current: Option<usize>,
}

static JOURNAL: Mutex<Journals> = Mutex::new(Journals {
    all: Vec::new(),
    current: None,
});

fn journal() -> std::sync::MutexGuard<'static, Journals> {
    JOURNAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn dir_of(ws: &Workspace) -> PathBuf {
    ws.state_dir().join("new-files")
}

/// Makes this process list its new files in `ws`'s journal and clears what processes that are gone left in it.
/// The journals of other workspaces it has used stay open until [`end`].
pub fn begin(ws: &Workspace) {
    clear(ws);
    let dir = dir_of(ws);
    let mut guard = journal();
    let at = match guard.all.iter().position(|j| j.dir == dir) {
        Some(at) => at,
        None => {
            guard.all.push(Journal {
                root: ws.root.clone(),
                dir,
                own: None,
            });
            guard.all.len() - 1
        }
    };
    guard.current = Some(at);
}

/// Notes `file`, which this process is about to make, so a kill at any point leaves a trace of it.
pub fn note(file: &Path) {
    let mut guard = journal();
    let Some(j) = guard.current.and_then(|at| guard.all.get_mut(at)) else {
        return;
    };
    let Ok(relative) = file.strip_prefix(&j.root) else {
        return;
    };
    let Some(mut line) = path_bytes(relative).filter(|b| !b.contains(&b'\n')) else {
        return;
    };
    line.push(b'\n');
    if j.own.is_none() {
        j.own = open_own(&j.dir);
    }
    if let Some((_, out)) = j.own.as_mut() {
        let _ = out.write_all(&line);
    }
}

#[cfg(unix)]
fn path_bytes(path: &Path) -> Option<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;
    Some(path.as_os_str().as_bytes().to_vec())
}

#[cfg(not(unix))]
fn path_bytes(path: &Path) -> Option<Vec<u8>> {
    Some(path.to_str()?.replace('\\', "/").into_bytes())
}

fn open_own(dir: &Path) -> Option<(PathBuf, File)> {
    std::fs::create_dir_all(dir).ok()?;
    for n in 0.. {
        let path = dir.join(format!("{}-{n}", std::process::id()));
        // Windows locks no file that is open for appending alone.
        let opened = (OpenOptions::new().read(true).append(true))
            .create_new(true)
            .open(&path);
        match opened {
            Ok(file) => {
                // Without a lock the journal ages out instead.
                let _ = file.try_lock();
                return Some((path, file));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return None,
        }
    }
    None
}

/// The file that writers of `dir` and its sweep lock. The temporary files are never locked: one may be renamed into
/// place at any moment, and a Windows lock would then keep readers out of the file it became.
fn writers(dir: &Path) -> std::io::Result<File> {
    let path = dir.join("new.lock");
    crate::platform::refuse_linked_state(&path)?;
    (OpenOptions::new().read(true).write(true).create(true))
        .truncate(false)
        .open(path)
}

/// Keeps the sweep of `dir` from removing anything until the result is dropped.
pub fn writing(dir: &Path) -> std::io::Result<Option<File>> {
    let file = writers(dir)?;
    // A disk without locks fails this, and there the sweep removes nothing.
    Ok(file.lock_shared().is_ok().then_some(file))
}

/// Removes the temporary files of [`crate::platform::write_whole`] in `dir`, unless a process is writing there.
pub fn sweep(dir: &Path) {
    let Ok(alone) = writers(dir) else {
        return;
    };
    if alone.try_lock().is_err() {
        return;
    }
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let owner = name.to_str().and_then(|n| n.strip_suffix(".new"));
        let pid = owner.and_then(|n| n.rsplit_once('.')).map(|(_, p)| p);
        if pid.is_none_or(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
            || !entry.file_type().is_ok_and(|t| t.is_file())
        {
            continue;
        }
        let _ = std::fs::remove_file(entry.path());
    }
}

/// Removes this process's journals; every file they name has been renamed or removed by now.
pub fn end() {
    let Ok(mut guard) = JOURNAL.try_lock() else {
        return;
    };
    guard.current = None;
    for j in guard.all.drain(..) {
        if let Some((path, file)) = j.own {
            drop(file);
            let _ = std::fs::remove_file(&path);
            if let Some(dir) = path.parent() {
                let _ = std::fs::remove_dir(dir);
            }
        }
    }
}

fn clear(ws: &Workspace) {
    for entry in std::fs::read_dir(dir_of(ws))
        .into_iter()
        .flatten()
        .flatten()
    {
        let path = entry.path();
        let Ok(file) = File::open(&path) else {
            continue;
        };
        if !gone(&file, file.try_lock_shared()) {
            continue;
        }
        let bytes = std::fs::read(&path).unwrap_or_default();
        for line in bytes.split(|b| *b == b'\n') {
            remove_left(ws, line);
        }
        drop(file);
        let _ = std::fs::remove_file(&path);
    }
    let _ = std::fs::remove_dir(dir_of(ws));
}

/// Whether the process that listed in `file` is gone: nobody holds its lock, or on a disk without locks it is old.
fn gone(file: &File, locked: Result<(), TryLockError>) -> bool {
    match locked {
        Ok(()) => true,
        Err(TryLockError::WouldBlock) => false,
        Err(TryLockError::Error(_)) => file
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age >= ABANDONED)),
    }
}

/// Removes `relative` under the root only if it is an ordinary path to a plain file named as a new file is; the
/// journal is a file anyone can write, so it proves nothing.
fn remove_left(ws: &Workspace, relative: &[u8]) {
    let name = relative.rsplit(|b| *b == b'/').next().unwrap_or_default();
    if !std::str::from_utf8(name).is_ok_and(is_new_name)
        || pyn_gitwork::check_path(relative).is_err()
        || pyn_gitwork::beyond_link(&ws.root, relative)
        || std::str::from_utf8(relative).is_ok_and(|r| ws.dest(r).is_err())
    {
        return;
    }
    let path = pyn_gitwork::fs_path(&ws.root, relative);
    if std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
        let _ = std::fs::remove_file(path);
    }
}

fn is_new_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(".pyn-new-") else {
        return false;
    };
    let mut parts = rest.split('-');
    let number =
        |p: Option<&str>| p.is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    number(parts.next()) && number(parts.next()) && parts.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_names_pyn_makes_are_new_files() {
        assert!(is_new_name(".pyn-new-12-0"));
        assert!(!is_new_name(".pyn-new-notes"));
        assert!(!is_new_name(".pyn-new-12-"));
        assert!(!is_new_name(".pyn-new-1-2-3"));
        assert!(!is_new_name("a.pyn-new-1-2"));
    }

    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Read through the handle that holds the lock: on Windows no other one can read the file.
    fn journal_text() -> Vec<u8> {
        use std::io::{Read, Seek};
        let mut guard = journal();
        let (_, file) = guard.all[0].own.as_mut().unwrap();
        let mut text = Vec::new();
        file.rewind().unwrap();
        file.read_to_end(&mut text).unwrap();
        text
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pyn-new-files-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn set_journal(root: &Path) -> PathBuf {
        let dir = root.join("journal");
        let mut guard = journal();
        guard.all.clear();
        guard.all.push(Journal {
            root: root.to_path_buf(),
            dir: dir.clone(),
            own: None,
        });
        guard.current = Some(0);
        dir
    }

    #[test]
    fn a_file_that_was_there_is_not_noted_and_one_pyn_made_is() {
        let _one = serial();
        let root = scratch("noted");
        set_journal(&root);
        let n = std::cell::Cell::new(0);
        let name = |_: ()| format!(".pyn-new-{}-{}", std::process::id(), n.get());
        std::fs::write(root.join(name(())), "theirs").unwrap();
        let (made, _) = crate::workspace::new_beside_for_test(&root.join("f"), || {
            n.set(n.get() + 1);
            n.get() - 1
        })
        .unwrap();
        assert_eq!(
            made,
            root.join(format!(".pyn-new-{}-1", std::process::id()))
        );
        assert_eq!(
            String::from_utf8(journal_text()).unwrap(),
            format!(".pyn-new-{}-1\n", std::process::id())
        );
        end();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_file_is_noted_before_it_is_made() {
        let _one = serial();
        let root = scratch("before");
        set_journal(&root);
        crate::workspace::new_beside_for_test(&root.join("missing/f"), || 7).unwrap_err();
        assert_eq!(
            String::from_utf8(journal_text()).unwrap(),
            format!("missing/.pyn-new-{}-7\n", std::process::id())
        );
        end();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_name_that_is_not_utf8_is_noted() {
        let _one = serial();
        use std::os::unix::ffi::OsStrExt;
        let root = scratch("bytes");
        set_journal(&root);
        note(&root.join(std::ffi::OsStr::from_bytes(b"d\xff/.pyn-new-1-2")));
        assert_eq!(journal_text(), b"d\xff/.pyn-new-1-2\n");
        end();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_journal_of_the_old_folder_stays_open_when_the_workspace_changes() {
        let _one = serial();
        let (a, b) = (scratch("old-a"), scratch("old-b"));
        let dir_a = set_journal(&a);
        note(&a.join(".pyn-new-1-1"));
        let list = std::fs::read_dir(&dir_a)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        {
            let mut guard = journal();
            guard.all.push(Journal {
                root: b.clone(),
                dir: b.join("journal"),
                own: None,
            });
            guard.current = Some(1);
        }
        let held = std::fs::File::open(&list).unwrap();
        assert!(
            held.try_lock_shared().is_err(),
            "still locked by this process"
        );
        end();
        assert!(!list.exists());
        std::fs::remove_dir_all(&a).unwrap();
        std::fs::remove_dir_all(&b).unwrap();
    }

    #[test]
    fn on_a_disk_without_locks_a_journal_goes_after_a_day() {
        let root = scratch("age");
        let path = root.join("list");
        let file = File::create(&path).unwrap();
        let unsupported = || Err(TryLockError::Error(std::io::ErrorKind::Unsupported.into()));
        assert!(!gone(&file, unsupported()), "a new journal stays");
        let old = std::time::SystemTime::now() - ABANDONED - Duration::from_secs(60);
        file.set_modified(old).unwrap();
        assert!(gone(&file, unsupported()));
        let recent = std::time::SystemTime::now() - ABANDONED + Duration::from_secs(600);
        file.set_modified(recent).unwrap();
        assert!(!gone(&file, unsupported()));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
