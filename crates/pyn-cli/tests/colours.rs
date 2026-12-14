//! Colour in the command line: every way to switch it on and off, git's bytes for `status` and `branch`, the words of
//! messages, and that taking the colours out leaves the plain text. No test here has a terminal: `CLICOLOR_FORCE`,
//! the flags and the settings stand in for one.

use crate::common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::{REPO, start};
use tempfile::{TempDir, tempdir};

const RED: &str = "\x1b[31m";
const GREEN: &str = "\x1b[32m";
const RESET: &str = "\x1b[m";

/// `text` without escape sequences.
fn strip(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            for n in chars.by_ref() {
                if n.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

struct Rig {
    _tmp: TempDir,
    root: PathBuf,
    home: PathBuf,
}

impl Rig {
    fn new() -> Self {
        Self::with_config("")
    }

    fn with_config(extra: &str) -> Self {
        let tmp = tempdir().unwrap();
        let root = pyn_git::canonicalize(tmp.path()).unwrap();
        let home = root.join("home");
        fs::create_dir_all(&home).unwrap();
        fs::write(
            home.join(".gitconfig"),
            format!("[user]\n\tname = T\n\temail = t@example.com\n{extra}"),
        )
        .unwrap();
        fs::create_dir_all(root.join("work")).unwrap();
        Rig {
            _tmp: tmp,
            root,
            home,
        }
    }

    fn work(&self) -> PathBuf {
        self.root.join("work")
    }

    fn pyn(&self, cwd: &Path, args: &[&str], vars: &[(&str, &str)]) -> Out {
        let o = Command::new(env!("CARGO_BIN_EXE_pyn"))
            .current_dir(cwd)
            .args(args)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .env("GIT_COMMITTER_DATE", "1700000000 +0000")
            .envs(vars.iter().copied())
            .output()
            .unwrap();
        Out {
            code: o.status.code().unwrap(),
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
        }
    }

    fn ok(&self, args: &[&str]) -> String {
        let o = self.pyn(&self.work(), args, &[]);
        assert_eq!(o.code, 0, "pyn {args:?}: {}", o.stderr);
        o.stdout
    }

    fn started() -> Self {
        Self::with_repo("")
    }

    fn with_repo(config: &str) -> Self {
        let rig = Self::with_config(config);
        rig.ok(&["init-git"]);
        rig
    }

    fn write(&self, name: &str, text: &str) {
        fs::write(self.work().join(name), text).unwrap();
    }

    /// One commit holding `a`, then `a` modified, `b` untracked.
    fn dirty(&self) {
        self.write("a", "one\n");
        self.ok(&["add", "a"]);
        self.ok(&["commit", "-m", "one"]);
        self.write("a", "two\n");
        self.write("b", "new\n");
    }
}

const FORCE: [(&str, &str); 1] = [("CLICOLOR_FORCE", "1")];

#[test]
fn short_status_is_painted_with_gits_bytes() {
    let rig = Rig::started();
    rig.write("a", "x\n");
    rig.write("b", "y\n");
    rig.ok(&["add", "a"]);
    let out = rig.pyn(&rig.work(), &["status", "-sb"], &FORCE);
    assert_eq!(
        out.stdout,
        format!("## No commits yet on {GREEN}main{RESET}\n{GREEN}A{RESET}  a\n{RED}??{RESET} b\n")
    );
    let plain = rig.ok(&["status", "-sb"]);
    assert_eq!(plain, "## No commits yet on main\nA  a\n?? b\n");
}

#[test]
fn a_modified_file_is_red_in_the_work_tree_column() {
    let rig = Rig::started();
    rig.dirty();
    let out = rig.pyn(&rig.work(), &["status", "-sb"], &FORCE);
    assert_eq!(
        out.stdout,
        format!("## {GREEN}main{RESET}\n {RED}M{RESET} a\n{RED}??{RESET} b\n")
    );
}

#[test]
fn the_status_table_and_the_branch_list_lose_nothing_without_their_colours() {
    let rig = Rig::started();
    rig.dirty();
    rig.ok(&["branch", "dev"]);
    for args in [
        &["status"][..],
        &["status", "-s"],
        &["status", "-sb"],
        &["branch"],
        &["branch", "-v"],
        &["branch", "-vv"],
        &["branch", "-a"],
    ] {
        let plain = rig.ok(args);
        let painted = rig.pyn(&rig.work(), args, &FORCE).stdout;
        assert_ne!(plain, painted, "{args:?} was not painted");
        assert_eq!(strip(&painted), plain, "{args:?}");
    }
}

#[test]
fn the_branch_list_is_painted_with_gits_bytes() {
    let rig = Rig::started();
    rig.dirty();
    rig.ok(&["branch", "dev"]);
    let out = rig.pyn(&rig.work(), &["branch"], &FORCE).stdout;
    assert_eq!(out, format!("  dev{RESET}\n* {GREEN}main{RESET}\n"));
    let verbose = rig.pyn(&rig.work(), &["branch", "-v"], &FORCE).stdout;
    let mut lines = verbose.lines();
    assert!(
        lines
            .next()
            .unwrap()
            .starts_with(&format!("  dev {RESET} ")),
        "{verbose:?}"
    );
    assert!(
        lines
            .next()
            .unwrap()
            .starts_with(&format!("* {GREEN}main{RESET} ")),
        "{verbose:?}"
    );
}

#[test]
fn slots_change_the_colors() {
    let rig = Rig::with_repo(
        "[color \"status\"]\n\tchanged = blue\n\tuntracked = magenta\n[color \"branch\"]\n\tcurrent = yellow\n",
    );
    rig.dirty();
    let out = rig.pyn(&rig.work(), &["status", "-s"], &FORCE).stdout;
    assert_eq!(out, format!(" \x1b[34mM{RESET} a\n\x1b[35m??{RESET} b\n"));
    let list = rig.pyn(&rig.work(), &["branch"], &FORCE).stdout;
    assert_eq!(list, format!("* \x1b[33mmain{RESET}\n"));
}

#[test]
fn every_way_to_switch_colour_on_and_off() {
    let ui = |value: &str| format!("[color]\n\tui = {value}\n");
    // (settings, arguments, variables, painted)
    type Case<'a> = (String, Vec<&'a str>, Vec<(&'a str, &'a str)>, bool);
    let cases: Vec<Case> = vec![
        (String::new(), vec![], vec![], false),
        (String::new(), vec![], vec![("CLICOLOR_FORCE", "1")], true),
        (String::new(), vec![], vec![("CLICOLOR_FORCE", "0")], false),
        (String::new(), vec!["--color=always"], vec![], true),
        (String::new(), vec!["--color"], vec![], true),
        (
            String::new(),
            vec!["--color=auto"],
            vec![("CLICOLOR_FORCE", "1")],
            false,
        ),
        (
            String::new(),
            vec!["--color=never"],
            vec![("CLICOLOR_FORCE", "1")],
            false,
        ),
        (
            String::new(),
            vec!["--no-color"],
            vec![("CLICOLOR_FORCE", "1")],
            false,
        ),
        (
            String::new(),
            vec!["--color=always", "--no-color"],
            vec![],
            false,
        ),
        (
            String::new(),
            vec!["--no-color", "--color=always"],
            vec![],
            true,
        ),
        (
            String::new(),
            vec![],
            vec![("NO_COLOR", "1"), ("CLICOLOR_FORCE", "1")],
            false,
        ),
        (
            String::new(),
            vec!["--color=always"],
            vec![("NO_COLOR", "1")],
            true,
        ),
        (
            String::new(),
            vec![],
            vec![("CLICOLOR_FORCE", "1"), ("TERM", "dumb")],
            true,
        ),
        (ui("always"), vec![], vec![], true),
        (ui("never"), vec![], vec![], false),
        (ui("never"), vec![], vec![("CLICOLOR_FORCE", "1")], true),
        (ui("always"), vec![], vec![("NO_COLOR", "1")], false),
        (ui("always"), vec!["--color=never"], vec![], false),
        (ui("auto"), vec![], vec![], false),
        (ui("true"), vec![], vec![], false),
        (ui("false"), vec![], vec![("CLICOLOR_FORCE", "1")], true),
        (
            format!("{}\tstatus = never\n", ui("always")),
            vec![],
            vec![],
            false,
        ),
        ("[color]\n\tstatus = always\n".into(), vec![], vec![], true),
        ("[color]\n\tbranch = always\n".into(), vec![], vec![], false),
        (
            format!("{}\tstatus = auto\n", ui("always")),
            vec![],
            vec![],
            false,
        ),
    ];
    for (n, (config, flags, vars, painted)) in cases.into_iter().enumerate() {
        let rig = Rig::with_repo(&config);
        rig.dirty();
        let mut args = vec!["status", "-s"];
        args.extend(flags.iter().copied());
        let out = rig.pyn(&rig.work(), &args, &vars);
        assert_eq!(out.code, 0, "case {n}: {}", out.stderr);
        assert_eq!(
            out.stdout.contains('\x1b'),
            painted,
            "case {n}: {config:?} {flags:?} {vars:?}: {:?}",
            out.stdout
        );
        assert_eq!(strip(&out.stdout), " M a\n?? b\n", "case {n}");
    }
}

#[test]
fn machine_formats_are_never_painted() {
    let rig = Rig::started();
    rig.dirty();
    for args in [
        &["status", "--porcelain", "--color=always"][..],
        &["status", "--porcelain", "-b", "--color=always"],
    ] {
        let out = rig.pyn(&rig.work(), args, &FORCE);
        assert!(!out.stdout.contains('\x1b'), "{args:?}: {:?}", out.stdout);
    }
}

// Windows has no such file names.
#[cfg(unix)]
#[test]
fn a_file_name_with_escape_codes_cannot_paint() {
    let rig = Rig::started();
    rig.dirty();
    rig.write("evil\x1b[31mred\x1b[m.txt", "x\n");
    for args in [&["status"][..], &["status", "-s"]] {
        let plain = rig.ok(args);
        let painted = rig.pyn(&rig.work(), args, &FORCE).stdout;
        assert!(!plain.contains('\x1b'), "{args:?}: {plain:?}");
        assert_eq!(strip(&painted), plain, "{args:?}");
        assert!(
            !painted.contains("\x1b[31mred"),
            "{args:?}: the name painted: {painted:?}"
        );
    }
}

#[test]
fn only_the_word_of_a_message_is_painted() {
    let rig = Rig::new();
    let outside = rig.work();
    let plain = rig.pyn(&outside, &["status"], &[]);
    assert_ne!(plain.code, 0);
    assert!(!plain.stderr.contains('\x1b'), "{:?}", plain.stderr);
    let painted = rig.pyn(&outside, &["status"], &FORCE);
    let words = plain.stderr.clone();
    assert_eq!(strip(&painted.stderr), words);
    let (word, rest) = words.split_once(": ").unwrap();
    assert!(
        painted
            .stderr
            .starts_with(&format!("{RED}{word}:{RESET} {rest}")[..word.len() + 10]),
        "{:?}",
        painted.stderr
    );
    let off = rig.pyn(&outside, &["status", "--color=never"], &FORCE);
    assert_eq!(off.stderr, words);
    let no = rig.pyn(
        &outside,
        &["status"],
        &[("NO_COLOR", "1"), ("CLICOLOR_FORCE", "1")],
    );
    assert_eq!(no.stderr, words);
}

#[test]
fn hints_are_quiet() {
    let rig = Rig::started();
    let out = rig.pyn(&rig.work(), &["add"], &FORCE);
    assert!(
        out.stderr.contains("\x1b[90mhint:\x1b[m Maybe you wanted"),
        "{:?}",
        out.stderr
    );
    let plain = rig.pyn(&rig.work(), &["add"], &[]);
    let words = plain.stderr.clone();
    assert_eq!(strip(&out.stderr), words);
}

#[test]
fn help_follows_the_same_switches() {
    let rig = Rig::new();
    let plain = rig.pyn(&rig.work(), &["status", "--help"], &[]);
    assert!(!plain.stdout.contains('\x1b'));
    let painted = rig.pyn(&rig.work(), &["status", "--help"], &FORCE);
    assert!(painted.stdout.contains('\x1b'));
    assert_eq!(strip(&painted.stdout), plain.stdout);
    for (args, vars) in [
        (
            vec!["--color=never", "status", "--help"],
            vec![("CLICOLOR_FORCE", "1")],
        ),
        (
            vec!["status", "--help"],
            vec![("NO_COLOR", "1"), ("CLICOLOR_FORCE", "1")],
        ),
    ] {
        let out = rig.pyn(&rig.work(), &args, &vars);
        assert_eq!(out.stdout, plain.stdout, "{args:?}");
    }
}

#[test]
fn modes_and_locks_are_painted_the_same_everywhere() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "a one", None);
    env.seed("alice", "Content/m.umap", "map one", None);
    let ws = env.dir("ws");
    env.ok(
        &env.dir("home"),
        "alice",
        &["clone", &env.source(REPO), ws.to_str().unwrap()],
    );
    let ws = pyn_git::canonicalize(&ws).unwrap();
    fs::write(ws.join("Source/a.cpp"), "edited").unwrap();
    fs::write(ws.join("notes.txt"), "x").unwrap();
    #[cfg(unix)]
    fs::write(ws.join("evil\x1b[31mred\x1b[m.txt"), "x").unwrap();
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    let force = |user: &str, args: &[&str]| {
        let o = env.run_with_vars(&ws, user, args, "UTC", &FORCE);
        assert!(
            o.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8(o.stdout).unwrap()
    };
    for args in [
        &["status"][..],
        &["files"],
        &["locks"],
        &["ls"],
        &["summary"],
    ] {
        let plain = env.ok(&ws, "alice", args);
        assert!(!plain.contains('\x1b'), "{args:?}: {plain:?}");
        let painted = force("alice", args);
        assert_eq!(strip(&painted), plain, "{args:?}");
        assert!(painted.contains('\x1b'), "{args:?}: {painted:?}");
    }
    let status = force("alice", &["status"]);
    assert!(
        status.contains(&format!("{GREEN}shared{RESET}")),
        "{status:?}"
    );
    assert!(status.contains("\x1b[33mexclusive\x1b[m"), "{status:?}");
    assert!(
        status.contains(&format!("{RED}modified{RESET}")),
        "{status:?}"
    );
    assert!(
        status.contains(&format!("{RED}untracked{RESET}")),
        "{status:?}"
    );
    assert!(status.contains("\x1b[36myou \u{b7} "), "{status:?}");
    assert!(status.contains("\x1b[1mMODE\x1b[m"), "{status:?}");
    let locks = force("bob", &["locks"]);
    assert!(
        locks.contains("\x1b[35malice"),
        "someone else's lock: {locks:?}"
    );
    let mine = force("alice", &["locks"]);
    assert!(mine.contains("\x1b[36malice"), "your lock: {mine:?}");
    let files = force("alice", &["files"]);
    assert!(
        files.contains(&format!("{GREEN}shared{RESET}")),
        "{files:?}"
    );
}

#[test]
fn json_is_never_painted() {
    let env = start();
    env.seed("alice", "a.txt", "one", None);
    let ws = env.dir("ws");
    env.ok(
        &env.dir("home"),
        "alice",
        &["clone", &env.source(REPO), ws.to_str().unwrap()],
    );
    let ws = pyn_git::canonicalize(&ws).unwrap();
    for args in [
        &["--json", "status", "--color=always"][..],
        &["--json", "files"],
        &["--json", "locks"],
    ] {
        let o = env.run_with_vars(&ws, "alice", args, "UTC", &FORCE);
        let out = String::from_utf8(o.stdout).unwrap();
        assert!(!out.contains('\x1b'), "{args:?}: {out:?}");
        serde_json::from_str::<serde_json::Value>(&out).unwrap();
    }
}
