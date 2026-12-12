//! The same steps in a pyn repository with no server and in a real git one, to compare the state they end in. Both use
//! SHA-256 (see [`Twin::sha1`]), one identity and one clock, so equal commits have equal ids.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

pub struct Twin {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    pub pyn: PathBuf,
    pub git: PathBuf,
    clock: Cell<i64>,
    /// A sequence editor both tools run.
    pub sheet: std::cell::RefCell<String>,
}

pub fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

impl Default for Twin {
    fn default() -> Self {
        Self::new()
    }
}

impl Twin {
    pub fn new() -> Self {
        Self::with_format("sha256")
    }

    /// Git stashes nothing in a SHA-256 repository before 2.45, so there the ids differ.
    pub fn sha1() -> Self {
        Self::with_format("sha1")
    }

    fn with_format(format: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = pyn_git::canonicalize(tmp.path()).unwrap();
        for dir in ["home", "cfg", "pyn", "git"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        let twin = Twin {
            _tmp: tmp,
            pyn: root.join("pyn"),
            git: root.join("git"),
            root,
            clock: Cell::new(1_700_000_000),
            sheet: std::cell::RefCell::new("true".into()),
        };
        let format = format!("--object-format={format}");
        twin.git_ok(&["init", "-q", &format, "-b", "main"]);
        twin.pyn_ok(&["init"]);
        // Only the pyn repository has a `.pyn`, which a real one would commit.
        fs::create_dir_all(twin.pyn.join(".pyn/local_only")).unwrap();
        fs::write(twin.pyn.join(".pyn/local_only/ignore"), ".pyn/\n").unwrap();
        fs::remove_file(twin.pyn.join(".pyn/pyn.toml")).unwrap();
        twin
    }

    pub fn store(&self) -> PathBuf {
        self.pyn.join(".pyn/local_only/store")
    }

    fn env(&self, cmd: &mut Command, dir: &Path) {
        let date = format!("{} +0000", self.clock.get());
        cmd.current_dir(dir)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.root.join("home"))
            .env("PYN_CONFIG_DIR", self.root.join("cfg"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("TZ", "UTC")
            .env("GIT_EDITOR", "true")
            .env("GIT_SEQUENCE_EDITOR", &*self.sheet.borrow())
            .stdin(Stdio::null());
        for who in ["AUTHOR", "COMMITTER"] {
            cmd.env(format!("GIT_{who}_NAME"), "Sol Reyes")
                .env(format!("GIT_{who}_EMAIL"), "sol@example.com")
                .env(format!("GIT_{who}_DATE"), &date);
        }
    }

    pub fn pyn_command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_pyn"));
        cmd.args(args);
        self.env(&mut cmd, &self.pyn);
        cmd
    }

    pub fn run_pyn(&self, args: &[&str]) -> Output {
        self.pyn_command(args).output().unwrap()
    }

    pub fn run_git(&self, args: &[&str]) -> Output {
        self.run_git_in(&self.git, args)
    }

    fn run_git_in(&self, dir: &Path, args: &[&str]) -> Output {
        let mut cmd = Command::new(crate::gitsrv::program("git"));
        cmd.args(["-c", "advice.detachedHead=false", "-c", "gc.auto=0"])
            .args(args);
        self.env(&mut cmd, dir);
        cmd.output().unwrap()
    }

    pub fn pyn_ok(&self, args: &[&str]) -> String {
        let out = self.run_pyn(args);
        assert!(out.status.success(), "pyn {args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    }

    pub fn git_ok(&self, args: &[&str]) -> String {
        let out = self.run_git(args);
        assert!(out.status.success(), "git {args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    }

    /// Real git on the store of the pyn repository.
    pub fn on_store(&self, args: &[&str]) -> String {
        let out = self.run_git_in(&self.store(), args);
        assert!(out.status.success(), "git {args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    }

    /// Runs a step in both, a second after the last one: (pyn, git).
    fn run_both(&self, args: &[&str]) -> (Output, Output) {
        self.clock.set(self.clock.get() + 1);
        let own: Vec<&str> = args
            .iter()
            .flat_map(|a| match *a {
                "--hard" => vec!["--hard", "--yes"],
                other => vec![other],
            })
            .collect();
        (self.run_pyn(&own), self.run_git(args))
    }

    /// A step both tools take; they must end with the same exit code, which it returns.
    pub fn both(&self, args: &[&str]) -> i32 {
        let (pyn, git) = self.run_both(args);
        assert_eq!(
            pyn.status.code(),
            git.status.code(),
            "{args:?}\npyn: {}{}\ngit: {}{}",
            text(&pyn.stdout),
            text(&pyn.stderr),
            text(&git.stdout),
            text(&git.stderr)
        );
        git.status.code().unwrap()
    }

    /// A step that both tools must complete.
    pub fn step(&self, args: &[&str]) {
        assert_eq!(self.both(args), 0, "{args:?}");
    }

    /// A step that both tools stop in.
    pub fn stops(&self, args: &[&str]) {
        assert_ne!(self.both(args), 0, "{args:?}");
    }

    /// A step that both tools refuse, pyn with `code`; git's own code for a refusal differs between its versions.
    pub fn refuses(&self, args: &[&str], code: i32) {
        let (pyn, git) = self.run_both(args);
        assert!(!git.status.success(), "git {args:?}: {}", text(&git.stdout));
        assert_eq!(
            pyn.status.code(),
            Some(code),
            "{args:?}: {}",
            text(&pyn.stderr)
        );
    }

    /// Writes a file in both work trees.
    pub fn write(&self, path: &str, content: impl AsRef<[u8]>) {
        for dir in [&self.pyn, &self.git] {
            let file = dir.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, content.as_ref()).unwrap();
        }
    }

    pub fn each(&self, change: impl Fn(&Path)) {
        change(&self.pyn);
        change(&self.git);
    }

    pub fn commit(&self, path: &str, content: &str, message: &str) {
        self.write(path, content);
        self.step(&["add", path]);
        self.step(&["commit", "-m", message]);
    }

    /// Every reflog of each repository, by ref: (pyn, git).
    pub fn logs(&self) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
        let read = |dir: PathBuf| {
            let mut out = BTreeMap::new();
            collect(&dir, &dir, &mut |name, path| {
                out.insert(name, fs::read_to_string(path).unwrap());
            });
            out
        };
        (
            read(self.store().join("logs")),
            read(self.git.join(".git/logs")),
        )
    }

    /// The files of both work trees: (pyn, git), each with its kind and content.
    pub fn trees(&self) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
        (files(&self.pyn), files(&self.git))
    }

    pub fn same_trees(&self) {
        let (pyn, git) = self.trees();
        assert_eq!(pyn, git);
    }
}

fn collect(root: &Path, dir: &Path, found: &mut dyn FnMut(String, &Path)) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if fs::symlink_metadata(&path).unwrap().is_dir() {
            collect(root, &path, found);
        } else {
            let name = path.strip_prefix(root).unwrap().to_string_lossy();
            found(name.into_owned(), &path);
        }
    }
}

/// Every file of a work tree but the repository's own, as `<kind> <content>`.
pub fn files(root: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    collect(root, root, &mut |name, path| {
        if name.starts_with(".git/") || name.starts_with(".pyn/") {
            return;
        }
        let meta = fs::symlink_metadata(path).unwrap();
        let shown = if meta.is_symlink() {
            format!("link {}", fs::read_link(path).unwrap().display())
        } else {
            let executable = std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o100;
            let kind = if executable != 0 {
                "executable"
            } else {
                "file"
            };
            format!("{kind} {}", fs::read(path).unwrap().escape_ascii())
        };
        out.insert(name, shown);
    });
    out
}
