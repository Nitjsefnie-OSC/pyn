//! Stored sign-ins, kept per server in the user's configuration directory and readable only by the owner.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub user: String,
    pub token: String,
}

#[derive(Default, Serialize, Deserialize)]
struct File {
    /// Server addresses the clear-text warning was already shown for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    cleartext_warned: Vec<String>,
    #[serde(default)]
    servers: BTreeMap<String, Entry>,
    /// Device proofs by server and user name, kept through a sign-out.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    devices: BTreeMap<String, BTreeMap<String, String>>,
}

const FILE_NAME: &str = "credentials.toml";

/// `$PYN_CONFIG_DIR`, else `$XDG_CONFIG_HOME/pyn`, else `%APPDATA%\pyn` on Windows, else `~/.config/pyn`.
pub fn dir() -> Result<PathBuf> {
    if let Ok(dir) = std::env::var("PYN_CONFIG_DIR") {
        return Ok(dir.into());
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        return Ok(PathBuf::from(xdg).join("pyn"));
    }
    if cfg!(windows)
        && let Some(appdata) = std::env::var_os("APPDATA").filter(|v| !v.is_empty())
    {
        return Ok(PathBuf::from(appdata).join("pyn"));
    }
    let home = crate::platform::home_dir()
        .context("cannot find a configuration directory: set HOME or PYN_CONFIG_DIR")?;
    Ok(home.join(".config").join("pyn"))
}

/// A missing file is empty; an unreadable or corrupt one is an error so a save cannot overwrite it.
fn read_in(dir: &Path) -> Result<File> {
    let path = dir.join(FILE_NAME);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(File::default()),
        Err(e) => bail!("cannot read {}: {}", path.display(), e.kind()),
    };
    toml::from_str(&text).map_err(|e| {
        let line = e.span().map_or(String::new(), |s| {
            let before = text.get(..s.start).unwrap_or_default();
            format!(" near line {}", before.matches('\n').count() + 1)
        });
        anyhow!(
            "{} is not a valid credentials file{line}; fix or remove it (nothing was changed)",
            path.display()
        )
    })
}

fn write_in(dir: &Path, file: &File) -> Result<()> {
    create_private_dir(dir)?;
    let text = toml::to_string_pretty(file)?;
    write_private(dir, &dir.join(FILE_NAME), &text)
}

#[cfg(unix)]
pub(crate) fn create_private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        .with_context(|| format!("restricting {}", dir.display()))
}

#[cfg(not(unix))]
pub(crate) fn create_private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))
}

/// Writes a private temp file beside `path`, syncs it and renames it into place.
pub(crate) fn write_private(dir: &Path, path: &Path, text: &str) -> Result<()> {
    use std::io::Write;

    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let _ = std::fs::remove_file(&tmp);
    let result = (|| -> Result<()> {
        let mut file = opts
            .open(&tmp)
            .with_context(|| format!("writing {}", tmp.display()))?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        crate::platform::replace_file(&tmp, path)
            .with_context(|| format!("replacing {}", path.display()))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
        return result;
    }
    #[cfg(unix)]
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

const LOCK_NAME: &str = ".credentials.lock";
const LOCK_WAIT: Duration = Duration::from_secs(10);
const LOCK_STALE: Duration = Duration::from_secs(30);

/// An advisory lock around the credentials read-modify-write: a lock file made with `create_new`,
/// removed on drop. One older than `LOCK_STALE` is taken as left by a crashed process and broken.
pub struct Lock {
    path: PathBuf,
}

/// The lock around a read and rewrite of the settings file at `path`, whose folder is made if missing.
pub fn lock_beside(path: &Path) -> Result<Lock> {
    let path = behind_links(path);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let mut name = std::ffi::OsString::from(".");
    name.push(path.file_name().unwrap_or_default());
    name.push(".lock");
    let lock = path.with_file_name(name);
    Lock::acquire_at((lock, &path), LOCK_WAIT, cfg!(windows), create_lock)
}

/// The file `path` leads to, or `path` when its links lead nowhere, named in its real folder if that can be resolved.
/// The links are read, as Windows names a file replaced while it is open by the place where it keeps deleted ones.
fn behind_links(path: &Path) -> PathBuf {
    use std::io::ErrorKind;

    let in_real_folder = |p: &Path| {
        let dir = std::fs::canonicalize(p.parent()?).ok()?;
        Some(dir.join(p.file_name()?))
    };
    // The folder of a bare name is empty, and an empty path cannot be resolved.
    let Some(given) = in_real_folder(&Path::new(".").join(path)) else {
        return path.to_path_buf();
    };
    let mut at = given.clone();
    // No system follows more than 63 links, so a longer way is a circle.
    for _ in 0..64 {
        let next = match std::fs::read_link(&at) {
            Ok(target) => in_real_folder(&at.with_file_name(target)),
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => None,
            Err(_) => return at,
        };
        let Some(next) = next else { break };
        at = next;
    }
    given
}

fn create_lock(path: &Path) -> std::io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true).open(path).map(drop)
}

impl Lock {
    fn acquire(dir: &Path) -> Result<Lock> {
        Lock::acquire_with(dir, LOCK_WAIT, cfg!(windows), create_lock)
    }

    fn acquire_with(
        dir: &Path,
        wait: Duration,
        windows: bool,
        create: impl FnMut(&Path) -> std::io::Result<()>,
    ) -> Result<Lock> {
        let file = dir.join(FILE_NAME);
        Lock::acquire_at((dir.join(LOCK_NAME), &file), wait, windows, create)
    }

    /// Takes the lock at `path`, which guards `file`.
    fn acquire_at(
        (path, file): (PathBuf, &Path),
        wait: Duration,
        windows: bool,
        mut create: impl FnMut(&Path) -> std::io::Result<()>,
    ) -> Result<Lock> {
        let started = Instant::now();
        loop {
            let error = match create(&path) {
                Ok(()) => return Ok(Lock { path }),
                Err(e) => e,
            };
            match error.kind() {
                std::io::ErrorKind::AlreadyExists => {
                    let age = std::fs::metadata(&path)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.elapsed().ok());
                    if age.is_some_and(|a| a > LOCK_STALE) && std::fs::remove_file(&path).is_ok() {
                        continue;
                    }
                }
                // Windows reports this for a lock file whose deletion is still pending.
                std::io::ErrorKind::PermissionDenied if windows => {}
                _ => {
                    return Err(error).with_context(|| format!("locking {}", path.display()));
                }
            }
            if started.elapsed() > wait {
                if error.kind() == std::io::ErrorKind::PermissionDenied {
                    return Err(error).with_context(|| format!("locking {}", path.display()));
                }
                bail!(
                    "another pyn command is updating {}; remove {} if none is running",
                    file.display(),
                    path.display()
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// No saved sign-in when there is no configuration directory; a damaged file is an error.
pub fn load(server: &str) -> Result<Option<Entry>> {
    let Ok(dir) = dir() else {
        return Ok(None);
    };
    Ok(read_in(&dir)?.servers.remove(server))
}

pub fn save(server: &str, entry: Entry) -> Result<()> {
    save_in(&dir()?, server, entry)
}

fn save_in(dir: &Path, server: &str, entry: Entry) -> Result<()> {
    create_private_dir(dir)?;
    let _lock = Lock::acquire(dir)?;
    let mut file = read_in(dir)?;
    file.servers.insert(server.to_string(), entry);
    write_in(dir, &file)
}

/// The addresses of the servers the person is signed in to; an unreadable file is an error.
pub fn signed_in_servers() -> Result<Vec<String>> {
    let Ok(dir) = dir() else {
        return Ok(Vec::new());
    };
    Ok(read_in(&dir)?.servers.into_keys().collect())
}

/// The proof an earlier sign-in of `user` on `server` returned.
pub fn device_proof(server: &str, user: &str) -> Result<Option<String>> {
    let Ok(dir) = dir() else {
        return Ok(None);
    };
    device_proof_in(&dir, server, user)
}

fn device_proof_in(dir: &Path, server: &str, user: &str) -> Result<Option<String>> {
    let file = read_in(dir)?;
    let users = file.devices.get(server);
    Ok(users.and_then(|u| u.get(&user.to_lowercase())).cloned())
}

/// Keeps a proof; a failure is only warned about, since the sign-in or change it came with stands.
pub fn remember_device_proof(server: &str, user: &str, proof: &str) {
    if let Err(e) = dir().and_then(|dir| save_device_proof_in(&dir, server, user, proof)) {
        eprintln!("warning: could not remember this device for {user}: {e:#}");
    }
}

fn save_device_proof_in(dir: &Path, server: &str, user: &str, proof: &str) -> Result<()> {
    create_private_dir(dir)?;
    let _lock = Lock::acquire(dir)?;
    let mut file = read_in(dir)?;
    let users = file.devices.entry(server.to_string()).or_default();
    users.insert(user.to_lowercase(), proof.to_string());
    write_in(dir, &file)
}

/// Forgets the sign-in for `server`; false if there was none.
pub fn remove(server: &str) -> Result<bool> {
    remove_in(&dir()?, server)
}

fn remove_in(dir: &Path, server: &str) -> Result<bool> {
    if !dir.exists() {
        return Ok(false);
    }
    let _lock = Lock::acquire(dir)?;
    let mut file = read_in(dir)?;
    let had = file.servers.remove(server).is_some();
    if had {
        write_in(dir, &file)?;
    }
    Ok(had)
}

/// Whether sending secrets to `server` would travel in clear text to a non-loopback host.
pub fn is_cleartext_remote(server: &str) -> bool {
    use reqwest::Url;

    let Ok(url) = Url::parse(server) else {
        return false;
    };
    if url.scheme() != "http" {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    !pyn_tls::is_loopback_host(host)
}

/// Prints the clear-text warning for `server` when it applies: always with `again`, else only if it was not
/// shown for this address before. Remembering it is best effort.
pub fn warn_cleartext(server: &str, again: bool) {
    // A refused address gets the refusal instead.
    let sends = crate::plaintext::allowed(server).unwrap_or(false);
    if !sends || !is_cleartext_remote(server) || (!again && warned(server)) {
        return;
    }
    eprintln!(
        "warning: {server} is NOT using TLS.\n\
         \x20 Passwords, tokens and everything this CLI sends to it can be read by anyone on the network path.\n\
         \x20 Put TLS in front of the server and use an https:// address (see docs/deployment/https.md).\n\
         \x20 This is shown once per address; `pyn login` and `pyn config set server` show it again."
    );
    let _ = dir().and_then(|dir| mark_warned_in(&dir, server));
}

fn warned(server: &str) -> bool {
    dir()
        .and_then(|dir| read_in(&dir))
        .is_ok_and(|f| f.cleartext_warned.iter().any(|s| s == server))
}

fn mark_warned_in(dir: &Path, server: &str) -> Result<()> {
    create_private_dir(dir)?;
    let _lock = Lock::acquire(dir)?;
    let mut file = read_in(dir)?;
    if !file.cleartext_warned.iter().any(|s| s == server) {
        file.cleartext_warned.push(server.to_string());
        write_in(dir, &file)?;
    }
    Ok(())
}

/// The token id inside a `pyn_<id>_<secret>` string.
pub fn token_id(token: &str) -> Option<&str> {
    token
        .strip_prefix("pyn_")?
        .split_once('_')
        .map(|(id, _)| id)
}

/// A password from `--password-stdin` (one line) or a hidden prompt.
pub fn read_password(prompt: &str, from_stdin: bool) -> Result<String> {
    if from_stdin {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        let line = line.trim_end_matches(['\r', '\n']).to_string();
        if line.is_empty() {
            bail!("no password on standard input");
        }
        return Ok(line);
    }
    ask_password(prompt)
}

fn ask_password(prompt: &str) -> Result<String> {
    rpassword::prompt_password(prompt).map_err(|e| {
        anyhow::anyhow!(
            "could not ask for the password ({e}); without a terminal, use --password-stdin"
        )
    })
}

/// One line of standard input after a prompt on standard error; echoed, as the code is short-lived.
pub fn read_code(prompt: &str) -> Result<String> {
    use std::io::Write;
    eprint!("{prompt}");
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let line = line.trim().to_string();
    if line.is_empty() {
        bail!("no code on standard input");
    }
    Ok(line)
}

/// The token for `--token`: the value itself, or one line of standard input for `-`. A value given on the
/// command line (`on_command_line`) is visible in the process list, so it earns a warning.
pub fn resolve_token(
    value: Option<String>,
    on_command_line: bool,
    stdin: &mut impl std::io::BufRead,
    warn: &mut impl std::io::Write,
) -> Result<Option<String>> {
    match value.as_deref() {
        Some("-") => {
            let mut line = String::new();
            stdin.read_line(&mut line)?;
            let line = line.trim_end_matches(['\r', '\n']).to_string();
            if line.is_empty() {
                bail!("no token on standard input");
            }
            Ok(Some(line))
        }
        Some(_) if on_command_line => {
            writeln!(
                warn,
                "warning: a token on the command line is visible in the process list; use `--token -` to read it from standard input, or PYN_TOKEN"
            )?;
            Ok(value)
        }
        _ => Ok(value),
    }
}

/// The token to use against `base`: `--token` (or `-` for standard input), else the saved sign-in.
pub fn token_for(cli_token: Option<String>, base: &str) -> Result<Option<String>> {
    let on_command_line = std::env::args()
        .skip(1)
        .any(|a| a == "--token" || a.starts_with("--token="));
    let given = resolve_token(
        cli_token,
        on_command_line,
        &mut std::io::stdin().lock(),
        &mut std::io::stderr(),
    )?;
    match given {
        Some(t) => Ok(Some(t)),
        None => Ok(load(base)?.map(|saved| saved.token)),
    }
}

/// Asks for a new password twice.
pub fn read_new_password(from_stdin: bool) -> Result<String> {
    let first = read_password("New password: ", from_stdin)?;
    if !from_stdin && ask_password("Repeat it: ")? != first {
        bail!("the passwords do not match");
    }
    Ok(first)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_proof_is_kept_per_server_and_user_through_a_sign_out() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("cfg");
        save_in(&dir, "https://a", entry("t")).unwrap();
        save_device_proof_in(&dir, "https://a", "Alice", "p1").unwrap();
        assert!(remove_in(&dir, "https://a").unwrap());
        let proof = |server, user| device_proof_in(&dir, server, user).unwrap();
        assert_eq!(proof("https://a", "alice").as_deref(), Some("p1"));
        assert_eq!(proof("https://a", "bob"), None);
        assert_eq!(proof("https://b", "alice"), None);
    }

    fn entry(token: &str) -> Entry {
        Entry {
            user: "alice".into(),
            token: token.into(),
        }
    }

    #[test]
    fn a_missing_file_is_empty_and_save_then_remove_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("cfg");
        assert!(read_in(&dir).unwrap().servers.is_empty());
        save_in(&dir, "https://a", entry("pyn_1_x")).unwrap();
        save_in(&dir, "https://b", entry("pyn_2_y")).unwrap();
        assert_eq!(read_in(&dir).unwrap().servers.len(), 2);
        assert!(remove_in(&dir, "https://a").unwrap());
        assert!(!remove_in(&dir, "https://a").unwrap());
        assert_eq!(read_in(&dir).unwrap().servers["https://b"].token, "pyn_2_y");
    }

    #[test]
    fn a_corrupt_file_is_an_error_that_save_and_remove_leave_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(FILE_NAME);
        let bad = "[servers.\"https://a\"]\nuser = \"u\"\ntoken = pyn_SECRETVALUE\n";
        std::fs::write(&path, bad).unwrap();
        let e = read_in(tmp.path()).err().unwrap().to_string();
        assert!(e.contains(FILE_NAME), "{e}");
        assert!(!e.contains("SECRETVALUE"), "{e}");
        assert!(save_in(tmp.path(), "https://b", entry("t")).is_err());
        assert!(remove_in(tmp.path(), "https://a").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), bad);
    }

    #[test]
    fn an_unreadable_path_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join(FILE_NAME)).unwrap();
        assert!(read_in(tmp.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn the_directory_and_file_are_private_and_existing_ones_are_tightened() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("a").join("cfg");
        save_in(&dir, "https://a", entry("t")).unwrap();
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join(FILE_NAME)), 0o600);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(dir.join(FILE_NAME), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        save_in(&dir, "https://b", entry("t")).unwrap();
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join(FILE_NAME)), 0o600);
    }

    #[test]
    fn writes_replace_the_file_and_leave_no_temp_files() {
        let tmp = tempfile::tempdir().unwrap();
        for i in 0..3 {
            save_in(tmp.path(), &format!("https://s{i}"), entry("t")).unwrap();
        }
        let names: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, [FILE_NAME]);
    }

    #[test]
    fn a_failed_write_keeps_the_previous_file() {
        let tmp = tempfile::tempdir().unwrap();
        save_in(tmp.path(), "https://a", entry("t")).unwrap();
        let before = std::fs::read_to_string(tmp.path().join(FILE_NAME)).unwrap();
        let blocker = tmp
            .path()
            .join(format!(".{FILE_NAME}.{}.tmp", std::process::id()));
        std::fs::create_dir(&blocker).unwrap();
        assert!(save_in(tmp.path(), "https://b", entry("t")).is_err());
        assert_eq!(
            std::fs::read_to_string(tmp.path().join(FILE_NAME)).unwrap(),
            before
        );
    }

    #[test]
    fn concurrent_saves_lose_no_entry_and_leave_no_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let dir = dir.clone();
                std::thread::spawn(move || {
                    save_in(&dir, &format!("https://s{i}"), entry("t")).unwrap()
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(read_in(&dir).unwrap().servers.len(), 8);
        assert!(!dir.join(LOCK_NAME).exists());
    }

    #[test]
    fn a_stale_lock_is_broken_and_a_fresh_one_is_waited_for() {
        let tmp = tempfile::tempdir().unwrap();
        let lock = tmp.path().join(LOCK_NAME);
        let stale = std::fs::File::create(&lock).unwrap();
        stale
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(120))
            .unwrap();
        save_in(tmp.path(), "https://a", entry("t")).unwrap();
        assert!(!lock.exists());

        std::fs::File::create(&lock).unwrap();
        let path = lock.clone();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            std::fs::remove_file(path).unwrap();
        });
        save_in(tmp.path(), "https://b", entry("t")).unwrap();
        release.join().unwrap();
        assert_eq!(read_in(tmp.path()).unwrap().servers.len(), 2);
    }

    fn refused() -> std::io::Error {
        std::io::ErrorKind::PermissionDenied.into()
    }

    #[test]
    fn a_refusal_on_windows_is_waited_out() {
        let tmp = tempfile::tempdir().unwrap();
        let mut calls = 0;
        let lock = Lock::acquire_with(tmp.path(), LOCK_WAIT, true, |_| {
            calls += 1;
            if calls < 3 { Err(refused()) } else { Ok(()) }
        });
        assert!(lock.is_ok());
        assert_eq!(calls, 3);
    }

    #[test]
    fn a_lasting_refusal_on_windows_ends_in_the_cause() {
        let tmp = tempfile::tempdir().unwrap();
        let wait = Duration::from_millis(100);
        let started = Instant::now();
        let e = Lock::acquire_with(tmp.path(), wait, true, |_| Err(refused()))
            .err()
            .unwrap();
        assert!(started.elapsed() >= wait);
        let text = format!("{e:#}");
        assert!(text.contains(LOCK_NAME), "{text}");
        let cause = e.downcast_ref::<std::io::Error>().unwrap();
        assert_eq!(cause.kind(), std::io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn a_refusal_elsewhere_fails_at_once() {
        let tmp = tempfile::tempdir().unwrap();
        let mut calls = 0;
        let lock = Lock::acquire_with(tmp.path(), LOCK_WAIT, false, |_| {
            calls += 1;
            Err(refused())
        });
        assert!(lock.is_err());
        assert_eq!(calls, 1);
    }

    #[test]
    fn the_lock_of_a_file_replaced_at_that_moment_is_beside_it() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let root = tempfile::tempdir().unwrap();
        let dir = std::fs::canonicalize(root.path()).unwrap();
        let (file, new) = (dir.join("config.toml"), dir.join("new"));
        let beside = dir.join(".config.toml.lock");
        std::fs::write(&file, "old").unwrap();
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let replacing = scope.spawn(|| {
                let mut replaced = 0;
                while !done.load(Ordering::Relaxed) {
                    // Windows may refuse one, as for a virus scanner; the old file then stands and the next is tried.
                    let one = std::fs::write(&new, "new")
                        .and_then(|()| crate::platform::replace_file(&new, &file));
                    replaced += usize::from(one.is_ok());
                }
                replaced
            });
            let started = Instant::now();
            let wrong = (0..10_000)
                .take_while(|_| started.elapsed() < Duration::from_secs(3))
                .find_map(|_| match lock_beside(&file) {
                    Ok(lock) if lock.path == beside => None,
                    Ok(lock) => Some(format!("locked {}", lock.path.display())),
                    Err(e) => Some(format!("{e:#}")),
                });
            done.store(true, Ordering::Relaxed);
            let replaced = replacing.join().unwrap();
            assert!(wrong.is_none(), "{wrong:?} after {replaced} replacements");
            assert!(replaced > 0);
        });
    }

    #[cfg(unix)]
    #[test]
    fn every_link_to_a_file_gives_the_lock_beside_that_file() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let dir = std::fs::canonicalize(root.path()).unwrap();
        std::fs::create_dir(dir.join("real")).unwrap();
        std::fs::create_dir(dir.join("links")).unwrap();
        for (target, link) in [
            (dir.join("real"), "folder"),
            (dir.join("real/config.toml"), "links/absolute"),
            ("../real/config.toml".into(), "links/relative"),
            ("relative".into(), "links/chain"),
            ("../gone/config.toml".into(), "links/lost"),
            ("circle".into(), "links/circle"),
            ("circle".into(), "links/into"),
        ] {
            symlink(target, dir.join(link)).unwrap();
        }
        let locked = |name: &str| {
            let lock = lock_beside(&dir.join(name)).unwrap();
            std::fs::canonicalize(&lock.path).unwrap()
        };
        let beside = dir.join("real/.config.toml.lock");
        assert_eq!(locked("folder/config.toml"), beside);
        // A save replaces a link that leads nowhere, so the lock is beside the link.
        assert_eq!(locked("links/chain"), dir.join("links/.chain.lock"));
        assert_eq!(locked("links/lost"), dir.join("links/.lost.lock"));
        assert!(!dir.join("gone").exists());
        assert_eq!(locked("links/into"), dir.join("links/.into.lock"));
        std::fs::write(dir.join("real/config.toml"), "").unwrap();
        for name in [
            "real/config.toml",
            "folder/config.toml",
            "links/absolute",
            "links/relative",
            "links/chain",
        ] {
            assert_eq!(locked(name), beside, "{name}");
        }
    }

    /// A directory in the lock's place cannot be removed as a file.
    #[cfg(unix)]
    #[test]
    fn a_stale_lock_that_cannot_be_removed_is_not_retried_forever() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(LOCK_NAME);
        std::fs::create_dir(&path).unwrap();
        std::fs::File::open(&path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(120))
            .unwrap();
        let (sent, done) = std::sync::mpsc::channel();
        let dir = tmp.path().to_path_buf();
        std::thread::spawn(move || {
            let lock = Lock::acquire_with(&dir, Duration::from_millis(100), false, |_| {
                Err(std::io::ErrorKind::AlreadyExists.into())
            });
            let _ = sent.send(lock.is_err());
        });
        assert_eq!(done.recv_timeout(Duration::from_secs(5)), Ok(true));
    }

    #[test]
    fn a_token_of_dash_is_read_from_stdin_and_a_command_line_value_warns() {
        let mut warn = Vec::new();
        let got = resolve_token(
            Some("-".into()),
            true,
            &mut "pyn_1_x\nrest".as_bytes(),
            &mut warn,
        );
        assert_eq!(got.unwrap().as_deref(), Some("pyn_1_x"));
        assert!(warn.is_empty());
        assert!(resolve_token(Some("-".into()), true, &mut "".as_bytes(), &mut warn).is_err());

        let got = resolve_token(Some("pyn_2_y".into()), true, &mut "".as_bytes(), &mut warn);
        assert_eq!(got.unwrap().as_deref(), Some("pyn_2_y"));
        assert!(
            String::from_utf8(warn.clone())
                .unwrap()
                .contains("--token -")
        );

        warn.clear();
        let got = resolve_token(Some("pyn_3_z".into()), false, &mut "".as_bytes(), &mut warn);
        assert_eq!(got.unwrap().as_deref(), Some("pyn_3_z"));
        assert!(warn.is_empty());
        assert_eq!(
            resolve_token(None, true, &mut "".as_bytes(), &mut warn).unwrap(),
            None
        );
    }

    #[test]
    fn only_non_loopback_http_is_flagged() {
        for s in [
            "http://localhost:7878",
            "http://127.0.0.1:7878",
            "http://127.1.2.3",
            "http://[::1]:7878",
            "https://example.com",
            "not a url",
        ] {
            assert!(!is_cleartext_remote(s), "{s}");
        }
        for s in [
            "http://example.com",
            "http://10.0.0.5:7878",
            "http://[2001:db8::1]",
        ] {
            assert!(is_cleartext_remote(s), "{s}");
        }
    }
}
