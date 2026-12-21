//! What differs between Unix and Windows for the CLI: the console, the home directory and replacing a file in place.

use std::path::{Path, PathBuf};

use crate::workspace::LOCAL_ONLY;

/// Lets a Windows console show the ANSI colour sequences the CLI writes; false when it will not, true elsewhere.
pub fn enable_colour() -> bool {
    #[cfg(windows)]
    return anstyle_query::windows::enable_ansi_colors() != Some(false);
    #[cfg(not(windows))]
    true
}

/// `HOME`, else `USERPROFILE` on Windows, as git looks for it.
pub fn home_dir() -> Option<PathBuf> {
    let var = |name| {
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    var("HOME").or_else(|| {
        if cfg!(windows) {
            var("USERPROFILE")
        } else {
            None
        }
    })
}

/// Renames `from` over `to`.
#[cfg(not(windows))]
pub fn replace_file(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::rename(from, to)
}

/// Renames `from` over `to`. Windows refuses to replace a read-only file, and for a moment one that a virus scanner or
/// indexer holds open, so a refused rename clears the attribute and is retried.
#[cfg(windows)]
pub fn replace_file(from: &Path, to: &Path) -> std::io::Result<()> {
    const ACCESS_DENIED: i32 = 5;
    const SHARING_VIOLATION: i32 = 32;
    const LOCK_VIOLATION: i32 = 33;
    let mut wait = std::time::Duration::from_millis(25);
    for _ in 0..6 {
        match std::fs::rename(from, to) {
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(ACCESS_DENIED | SHARING_VIOLATION | LOCK_VIOLATION)
                ) =>
            {
                if let Ok(meta) = std::fs::symlink_metadata(to)
                    && meta.is_file()
                    && meta.permissions().readonly()
                {
                    let mut perms = meta.permissions();
                    #[expect(
                        clippy::permissions_set_readonly_false,
                        reason = "Windows has no world-writable bits"
                    )]
                    perms.set_readonly(false);
                    let _ = std::fs::set_permissions(to, perms);
                }
                std::thread::sleep(wait);
                wait *= 2;
            }
            other => return other,
        }
    }
    std::fs::rename(from, to)
}

/// Fails when `path`, inside a `local_only` folder, is or lies below a symbolic link: pyn's own state never follows one.
/// The folder itself and what is above it may be links a person made.
pub fn refuse_linked_state(path: &Path) -> std::io::Result<()> {
    let is_state = |p: &Path| p.file_name().is_some_and(|n| n == "local_only");
    if !path.ancestors().skip(1).any(is_state) {
        return Ok(());
    }
    for at in path.ancestors().take_while(|a| !is_state(a)) {
        if std::fs::symlink_metadata(at).is_ok_and(|m| m.is_symlink()) {
            return Err(std::io::Error::other(format!(
                "refusing to go through {}: it is a symbolic link",
                at.display()
            )));
        }
    }
    Ok(())
}

/// Writes `bytes` beside the file and renames them into place, so an interrupted write leaves the old file; a symbolic
/// link keeps leading to the file.
pub fn write_whole(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    refuse_linked_state(path)?;
    // Asked of the path as given: `local_only` may itself be a link.
    let dir = (path.parent()).filter(|d| d.ends_with(Path::new(LOCAL_ONLY).join("state")));
    let dir = dir.map(Path::to_path_buf);
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut name = path.file_name().unwrap_or_default().to_owned();
    // A name of its own, so that writes of one file at once do not share it.
    static MADE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    name.push(format!(".{n}.{}.new", std::process::id()));
    let new = path.with_file_name(name);
    let _writing = match dir {
        Some(dir) => crate::new_files::writing(&dir)?,
        None => None,
    };
    let written = (|| {
        let mut out = std::fs::File::create(&new)?;
        out.write_all(bytes)?;
        out.sync_all()?;
        drop(out);
        if let Ok(old) = std::fs::metadata(&path) {
            std::fs::set_permissions(&new, old.permissions())?;
        }
        replace_file(&new, &path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&new);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_survive_a_sweep_beside_them_and_stay_readable() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("local_only/state");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("state.toml");
        write_whole(&file, b"state").unwrap();
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    crate::new_files::sweep(&dir);
                }
            });
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    // Error 33: a mandatory lock of Windows keeps the reader out.
                    if let Err(e) = std::fs::read(&file) {
                        assert!(!cfg!(windows) || e.raw_os_error() != Some(33), "{e}");
                    }
                }
            });
            let failed = (0..500).find_map(|_| write_whole(&file, b"state").err());
            done.store(true, Ordering::Relaxed);
            assert!(failed.is_none(), "{failed:?}");
        });
    }

    #[test]
    fn the_sweep_waits_for_writers_before_it_removes_anything() {
        let root = tempfile::tempdir().unwrap();
        let left = root.path().join("state.toml.0.1.new");
        std::fs::write(&left, "part").unwrap();
        let writing = crate::new_files::writing(root.path()).unwrap();
        crate::new_files::sweep(root.path());
        assert!(left.exists());
        drop(writing);
        crate::new_files::sweep(root.path());
        assert!(!left.exists());
    }

    #[test]
    fn a_read_only_file_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("new"), dir.path().join("old"));
        std::fs::write(&from, "new").unwrap();
        std::fs::write(&to, "old").unwrap();
        crate::workspace::set_read_only(&to, true).unwrap();
        replace_file(&from, &to).unwrap();
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "new");
        assert!(!from.exists());
    }
}
