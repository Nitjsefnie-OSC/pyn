//! A repository `pyn init` starts with no server: the whole workflow of one person, with no account and no network.

use crate::common;

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tempfile::{TempDir, tempdir};

/// A server that answers nothing and keeps the first bytes of every request.
struct Recorder {
    url: String,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Recorder {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let kept = seen.clone();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                kept.lock().unwrap().push(text(&buf[..n]));
                let _ = stream.write_all(
                    b"HTTP/1.1 503 Busy\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                );
            }
        });
        Recorder { url, seen }
    }

    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

const DEAD: &str = "http://127.0.0.1:1";

struct Solo {
    _tmp: TempDir,
    root: PathBuf,
    w: PathBuf,
}

impl Solo {
    /// A folder with no configuration anywhere.
    fn empty() -> Self {
        let tmp = tempdir().unwrap();
        let root = pyn_git::canonicalize(tmp.path()).unwrap();
        let w = root.join("w");
        for dir in ["home", "cfg", "w"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        Solo { _tmp: tmp, root, w }
    }

    /// A repository with an identity and no commit.
    fn new() -> Self {
        let s = Self::empty();
        s.ok(&["init"]);
        s.ok(&["config", "user.name", "Sol Reyes"]);
        s.ok(&["config", "user.email", "sol@example.com"]);
        s
    }

    fn run_with(&self, vars: &[(&str, &str)], args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_pyn"));
        cmd.args(args)
            .current_dir(&self.w)
            .env_clear()
            .env("HOME", self.root.join("home"))
            .env("USERPROFILE", self.root.join("home"))
            .env("PYN_CONFIG_DIR", self.root.join("cfg"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("TZ", "UTC")
            .stdin(Stdio::null());
        for name in ["PATH", "SYSTEMROOT"] {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        cmd.envs(vars.iter().copied()).output().unwrap()
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_with(&[], args)
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    }

    /// The exit code and the error text of a command that must fail.
    fn fails(&self, args: &[&str]) -> (i32, String) {
        let out = self.run(args);
        assert!(!out.status.success(), "{args:?}: {}", text(&out.stdout));
        (out.status.code().unwrap(), text(&out.stderr))
    }

    fn write(&self, path: &str, content: &str) {
        let file = self.w.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, content).unwrap();
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.w.join(path)).unwrap()
    }

    /// Writes `path`, stages it and commits; returns the commit's id.
    fn commit(&self, path: &str, content: &str, message: &str) -> String {
        self.write(path, content);
        self.ok(&["add", path]);
        self.ok(&["commit", "-m", message]);
        self.head()
    }

    fn json(&self, args: &[&str]) -> Value {
        let all: Vec<&str> = std::iter::once("--json")
            .chain(args.iter().copied())
            .collect();
        serde_json::from_str(&self.ok(&all)).unwrap()
    }

    fn head(&self) -> String {
        self.json(&["status"])["head"].as_str().unwrap().to_string()
    }

    /// Whether the settings still name no repository.
    fn is_local(&self) -> bool {
        !fs::read_to_string(self.config_file())
            .unwrap_or_default()
            .contains("repo")
    }

    /// Whether the current branch follows a server branch.
    fn follows(&self) -> bool {
        fs::read_to_string(self.w.join(".pyn/local_only/store/config"))
            .unwrap()
            .contains("[branch \"main\"]")
    }

    fn config_file(&self) -> PathBuf {
        self.w.join(".pyn/local_only/config.toml")
    }

    fn branch(&self) -> String {
        self.ok(&["branch", "--show-current"]).trim().to_string()
    }

    /// Standard output and error of a command that must succeed.
    fn all(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout) + &text(&out.stderr)
    }

    /// The paths `status` lists.
    fn changed(&self) -> Vec<String> {
        let status = self.json(&["status"]);
        let files = status["files"].as_array().unwrap();
        let path = |f: &Value| f["path"].as_str().unwrap().to_string();
        files.iter().map(path).collect()
    }

    /// `log` of `what` in the format `%<field>`, newest first.
    fn log(&self, field: &str, what: &[&str]) -> Vec<String> {
        let format = format!("--format=%{field}");
        let args: Vec<&str> = ["log", &format]
            .into_iter()
            .chain(what.iter().copied())
            .collect();
        self.ok(&args).lines().map(str::to_string).collect()
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn writable(path: &Path) -> bool {
    !fs::metadata(path).unwrap().permissions().readonly()
}

#[test]
fn one_person_works_from_init_to_a_merge_with_a_conflict_and_no_server() {
    let s = Solo::new();
    assert_eq!(s.ok(&["branch", "--show-current"]).trim(), "main");
    assert!(
        s.json(&["status"])["head"].is_null(),
        "the branch is unborn"
    );
    assert_eq!(s.ok(&["branch"]), "");

    s.write("story.txt", "one\ntwo\nthree\n");
    s.write("notes/todo.txt", "write\n");
    s.write(".pyn/ignore", "*.log\n");
    s.write("debug.log", "noise\n");
    s.ok(&["add", "."]);
    s.ok(&["commit", "-m", "First"]);
    let first = s.head();
    assert_eq!(first.len(), 64, "ids are SHA-256");
    assert!(s.changed().is_empty(), "{:?}", s.changed());
    assert_eq!(
        s.ok(&["show", "--format=", "--name-only"])
            .trim()
            .lines()
            .collect::<Vec<_>>(),
        [
            ".pyn/ignore",
            ".pyn/pyn.toml",
            "notes/todo.txt",
            "story.txt"
        ]
    );

    s.write("story.txt", "one\ntwo\nthree\nfour\n");
    assert_eq!(s.changed(), ["story.txt"]);
    assert_eq!(s.ok(&["diff", "--numstat"]).trim(), "1\t0\tstory.txt");
    s.ok(&["commit", "-am", "Fuorth line"]);
    s.ok(&["commit", "--amend", "-m", "Fourth line"]);
    assert_eq!(s.log("s", &[]), ["Fourth line", "First"]);
    assert_eq!(s.log("P", &[])[0], first);
    assert_eq!(s.ok(&["show", "HEAD~1:story.txt"]), "one\ntwo\nthree\n");
    assert_eq!(
        s.ok(&["diff", "--numstat", &first, "HEAD"]).trim(),
        "1\t0\tstory.txt"
    );

    s.ok(&["switch", "-c", "idea"]);
    s.commit("story.txt", "one\nTWO (idea)\nthree\nfour\n", "Idea");
    let idea = s.commit("extra.txt", "more\n", "Extra");
    s.ok(&["switch", "main"]);
    assert!(!s.w.join("extra.txt").exists());
    let main = s.commit("story.txt", "one\nTWO (main)\nthree\nfour\n", "Main");

    assert_eq!(s.fails(&["merge", "idea"]).0, 1);
    let marked = s.read("story.txt");
    assert!(
        marked.contains("<<<<<<<") && marked.contains("TWO (idea)"),
        "{marked}"
    );
    assert_eq!(s.json(&["status"])["counts"]["unmerged"], 1);
    assert_eq!(s.fails(&["commit", "-m", "too early"]).0, 128);
    s.ok(&["merge", "--abort"]);
    assert_eq!(s.read("story.txt"), "one\nTWO (main)\nthree\nfour\n");
    assert!(s.changed().is_empty());

    assert_eq!(s.fails(&["merge", "idea"]).0, 1);
    s.write("story.txt", "one\nTWO (both)\nthree\nfour\n");
    s.ok(&["add", "story.txt"]);
    s.ok(&["commit", "-m", "Merge the idea"]);
    assert_eq!(s.log("P", &[])[0], format!("{main} {idea}"));
    assert_eq!(s.read("extra.txt"), "more\n");
    assert!(s.changed().is_empty());
    assert_eq!(s.log("s", &[]).len(), 6, "merged commits are listed");
    s.ok(&["branch", "-d", "idea"]);
    assert_eq!(
        s.ok(&["show", "--format=%s", "--no-patch", &idea]).trim(),
        "Extra"
    );
}

#[test]
fn the_first_commit_may_change_no_file() {
    let s = Solo::new();
    s.ok(&["commit", "--allow-empty", "-m", "start"]);
    s.ok(&["commit", "--allow-empty", "-m", "again"]);
    assert_eq!(s.log("s", &[]), ["again", "start"]);
}

#[test]
fn allow_empty_records_a_replayed_commit_resolved_to_nothing() {
    for op in ["cherry-pick", "revert", "rebase"] {
        let s = Solo::new();
        s.commit("f.txt", "base\n", "base");
        s.ok(&["switch", "-c", "side"]);
        s.commit("f.txt", "theirs\n", "theirs");
        s.ok(&["switch", "main"]);
        let ours = s.commit("f.txt", "ours\n", "ours");
        // What the step stops on, and the file as the commit under it has it.
        let (args, kept, under) = match op {
            "cherry-pick" => (["cherry-pick", "side"], "ours\n", "ours"),
            "revert" => {
                s.commit("f.txt", "again\n", "again");
                (["revert", ours.as_str()], "again\n", "again")
            }
            _ => (["rebase", "side"], "theirs\n", "theirs"),
        };
        assert_eq!(s.fails(&args).0, 1, "{op}");
        s.write("f.txt", kept);
        s.ok(&["add", "f.txt"]);
        s.ok(&["commit", "--allow-empty", "-m", "keep"]);
        assert_eq!(s.log("s", &[])[..2], ["keep", under], "{op}");
        assert_eq!(s.changed(), [".pyn/pyn.toml"], "{op}");
    }
}

#[test]
fn every_commit_can_be_rewritten_moved_and_undone() {
    let s = Solo::new();
    let one = s.commit("a.txt", "1\n", "one");
    s.ok(&["tag", "start"]);
    s.ok(&["tag", "-a", "noted", "-m", "a note"]);
    s.commit("a.txt", "2\n", "two");
    s.ok(&["switch", "-c", "topic", "start"]);
    let topic = s.commit("b.txt", "b\n", "topic");
    s.ok(&["rebase", "main"]);
    assert_eq!(s.log("s", &[]), ["topic", "two", "one"]);
    assert_eq!(
        s.fails(&["rebase"]).0,
        128,
        "there is no upstream to assume"
    );
    assert_eq!(s.log("s", &["main..topic"]), ["topic"]);
    assert_eq!(s.log("s", &["a.txt"]), ["two", "one"]);
    assert_eq!(s.log("s", &["--author", "nobody"]), Vec::<String>::new());

    s.ok(&["switch", "main"]);
    s.ok(&["cherry-pick", &topic]);
    s.ok(&["revert", "--no-edit", "HEAD"]);
    assert!(!s.w.join("b.txt").exists());
    s.ok(&["reset", "--soft", "HEAD~1"]);
    assert_eq!(s.json(&["status"])["counts"]["staged"], 1);
    s.ok(&["restore", "--staged", "b.txt"]);
    s.ok(&["restore", "b.txt"]);
    assert_eq!(s.read("b.txt"), "b\n");
    // Nothing is published, so a reset reaches the first commit and comes back.
    let tip = s.head();
    s.ok(&["reset", "--hard", "--yes", &one]);
    assert_eq!((s.read("a.txt").as_str(), s.head()), ("1\n", one.clone()));
    s.ok(&["reset", "--hard", "--yes", &tip]);
    assert_eq!((s.read("a.txt").as_str(), s.head()), ("2\n", tip));

    s.write("a.txt", "scratch\n");
    s.ok(&["checkout", "--", "a.txt"]);
    assert_eq!(s.read("a.txt"), "2\n");
    for source in ["start", "noted", &one] {
        s.ok(&["checkout", source, "--", "a.txt"]);
        assert_eq!(s.read("a.txt"), "1\n", "{source}");
        s.ok(&["restore", "a.txt"]);
        s.ok(&["restore", "--source", source, "a.txt"]);
        assert_eq!(s.read("a.txt"), "1\n", "{source}");
        s.ok(&["restore", "a.txt"]);
    }
    s.ok(&["checkout", "topic", "--", "b.txt"]);
    s.ok(&["mv", "a.txt", "c.txt"]);
    s.ok(&["rm", "b.txt"]);
    s.ok(&["commit", "-m", "tidy"]);
    s.ok(&["checkout", "HEAD~1"]);
    assert_eq!(s.json(&["status"])["detached"], true);
    assert!(s.w.join("a.txt").exists());
    s.ok(&["switch", "-"]);
    assert!(s.w.join("c.txt").exists());
}

#[test]
fn a_rebase_conflict_and_a_folded_commit_are_resolved_locally() {
    let s = Solo::new();
    s.commit("a.png", "base\n", "base");
    s.ok(&["switch", "-c", "topic"]);
    s.commit("a.png", "topic\n", "topic");
    s.commit("b.txt", "b\n", "more");
    s.ok(&["switch", "main"]);
    s.commit("a.png", "main\n", "main");
    s.ok(&["switch", "topic"]);
    let before = s.head();
    assert_eq!(s.fails(&["rebase", "main"]).0, 1);
    s.ok(&["rebase", "--abort"]);
    assert_eq!(s.head(), before);
    assert_eq!(s.fails(&["rebase", "main"]).0, 1);
    s.write("a.png", "both\n");
    s.ok(&["add", "a.png"]);
    s.ok(&["rebase", "--continue"]);
    assert_eq!(s.log("s", &[]), ["more", "topic", "main", "base"]);

    s.commit("b.txt", "b2\n", "fixup! more");
    s.ok(&["rebase", "--autosquash", "HEAD~2"]);
    assert_eq!(s.log("s", &[]), ["more", "topic", "main", "base"]);
    assert_eq!(s.ok(&["show", "HEAD:b.txt"]), "b2\n");
}

#[test]
fn exclusive_rules_are_kept_and_block_nothing() {
    let s = Solo::new();
    s.commit("art/hero.png", "one\ntwo\nthree\n", "art");
    s.ok(&["add", "."]);
    s.ok(&["commit", "-m", "policy"]);
    assert!(s.read(".pyn/pyn.toml").contains("**/*.png"));
    let hero = s.w.join("art/hero.png");
    assert!(writable(&hero));

    s.write("art/hero.png", "ONE\ntwo\nthree\n");
    let status = s.json(&["status"]);
    assert_eq!(status["files"][0]["mode"], "exclusive");
    assert_eq!(status["counts"]["needs_lock"], 0);
    assert_eq!(status["exclusive_read_only"], false);
    s.ok(&["commit", "-am", "repaint"]);
    s.ok(&["switch", "-c", "side", "HEAD~1"]);
    assert!(writable(&hero), "a switch leaves it writable");
    s.commit("art/hero.png", "one\ntwo\nTHREE\n", "side");
    s.ok(&["switch", "main"]);
    s.ok(&["merge", "side"]);
    assert_eq!(s.read("art/hero.png"), "ONE\ntwo\nTHREE\n");
    assert!(writable(&hero));

    // A policy that makes everything exclusive changes nothing here either, and one that does not parse is refused.
    s.commit(
        ".pyn/pyn.toml",
        "[meta]\ndefault = \"exclusive\"\n",
        "all exclusive",
    );
    s.ok(&["switch", "-c", "next"]);
    s.commit("art/hero.png", "next\n", "next");
    s.ok(&["switch", "main"]);
    s.commit("art/hero.png", "main\n", "main");
    assert_eq!(s.fails(&["merge", "next"]).0, 1);
    s.ok(&["checkout", "--theirs", "--", "art/hero.png"]);
    s.ok(&["add", "art/hero.png"]);
    s.ok(&["commit", "-m", "merged"]);
    assert_eq!(s.read("art/hero.png"), "next\n");
    s.write(".pyn/pyn.toml", "not toml");
    assert_eq!(s.fails(&["commit", "-am", "broken"]).0, 128);
}

#[test]
fn a_file_both_sides_added_without_a_policy_file_conflicts_by_content() {
    let s = Solo::new();
    fs::remove_file(s.w.join(".pyn/pyn.toml")).unwrap();
    s.commit("a.txt", "a\n", "first");
    s.ok(&["switch", "-c", "side"]);
    s.commit("new.txt", "theirs\n", "side");
    s.ok(&["switch", "main"]);
    s.commit("new.txt", "ours\n", "main");

    let out = s.run(&["merge", "side"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let said = text(&out.stdout) + &text(&out.stderr);
    assert!(!said.contains("exclusive"), "{said}");
    let marked = s.read("new.txt");
    assert!(marked.contains("<<<<<<< HEAD\nours\n"), "{marked}");
    assert!(
        marked.contains("=======\ntheirs\n>>>>>>> side\n"),
        "{marked}"
    );
}

#[test]
fn a_merge_without_a_policy_file_changes_nothing_when_the_server_cannot_give_its_policy() {
    let env = common::start_empty();
    let s = Solo::new();
    fs::remove_file(s.w.join(".pyn/pyn.toml")).unwrap();
    s.commit("a.txt", "one\ntwo\nthree\n", "first");
    s.ok(&["switch", "-c", "side"]);
    s.commit("a.txt", "ONE\ntwo\nthree\n", "side");
    s.ok(&["switch", "main"]);
    let main = s.commit("a.txt", "one\ntwo\nTHREE\n", "main");
    s.ok(&["config", "set", "server", &env.url]);
    s.ok(&["config", "set", "repo", "alice/missing"]);

    let err = env.fails(&s.w, "alice", &["merge", "side"]);
    assert!(err.contains("repo_not_found"), "{err}");
    assert_eq!(s.read("a.txt"), "one\ntwo\nTHREE\n");
    // Without the setting `status` asks no server.
    s.ok(&["config", "unset", "repo"]);
    assert_eq!(s.head(), main);
}

#[test]
fn a_commit_needs_an_identity_and_never_makes_one_up() {
    let s = Solo::empty();
    s.ok(&["init"]);
    s.write("a.txt", "a\n");
    s.ok(&["add", "a.txt"]);
    let refused = |s: &Solo| {
        let (code, err) = s.fails(&["commit", "-m", "x"]);
        assert_eq!(code, 128);
        assert!(
            err.contains("user.name") && err.contains("user.email"),
            "{err}"
        );
        let status = s.json(&["status"]);
        assert!(status["head"].is_null());
        assert_eq!(status["counts"]["staged"], 1);
    };
    refused(&s);
    s.ok(&["config", "--global", "user.name", "Sol"]);
    refused(&s);
    s.ok(&["config", "--global", "user.email", "sol@example.com"]);
    s.ok(&["commit", "-m", "x"]);
    s.ok(&["config", "user.name", "Local Sol"]);
    assert_eq!(s.ok(&["config", "user.name"]).trim(), "Local Sol");
    s.write("a.txt", "b\n");
    let vars = [
        ("GIT_AUTHOR_NAME", "Ana"),
        ("GIT_AUTHOR_EMAIL", "ana@example.com"),
    ];
    let out = s.run_with(&vars, &["commit", "-am", "y"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(
        s.log("an <%ae> %cn <%ce>", &[]),
        [
            "Ana <ana@example.com> Local Sol <sol@example.com>",
            "Sol <sol@example.com> Sol <sol@example.com>"
        ]
    );
}

#[test]
fn what_needs_a_server_says_so_without_asking() {
    let s = Solo::new();
    let head = s.commit("hero.png", "x", "one");
    for args in [
        &["push"][..],
        &["push", "-u", "origin", "main"],
        &["fetch"],
        &["pull"],
        &["update"],
        &["lock", "hero.png"],
        &["unlock", "hero.png"],
        &["locks"],
        &["audit"],
        &["pr", "list"],
    ] {
        let (code, err) = s.fails(args);
        assert_eq!(code, 128, "{args:?}: {err}");
        assert!(err.contains("pyn config set repo"), "{args:?}: {err}");
    }
    assert_eq!(s.head(), head);
    assert!(
        !s.root.join("cfg/config.toml").exists(),
        "nothing was set up"
    );
}

#[test]
fn the_unborn_branch_can_be_renamed() {
    let s = Solo::new();
    s.ok(&["branch", "-m", "trunk"]);
    s.ok(&["switch", "-c", "dev"]);
    s.commit("a.txt", "a\n", "one");
    assert_eq!(s.ok(&["branch"]).trim(), "* dev");
    assert_eq!(s.fails(&["switch", "main"]).0, 128);
}

#[test]
fn the_only_copy_of_the_history_cannot_be_turned_off() {
    let s = Solo::new();
    s.commit("a.txt", "a\n", "one");
    assert_eq!(s.fails(&["config", "set", "local_store", "false"]).0, 128);
    assert_eq!(s.log("s", &[]), ["one"]);
}

#[test]
fn a_configured_server_that_is_down_does_not_disturb_a_repository_without_one() {
    let s = Solo::new();
    s.commit("a.txt", "1\n", "one");
    s.ok(&["config", "set", "--global", "server", DEAD]);
    s.ok(&["config", "set", "--global", "repo", "alice/game"]);
    let vars = [
        ("PYN_SERVER", DEAD),
        ("PYN_REPO", "alice/game"),
        ("PYN_TOKEN", "t"),
    ];
    let ok = |args: &[&str]| {
        let out = s.run_with(&vars, args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
    };
    s.write("a.txt", "2\n");
    for args in [
        &["status"][..],
        &["diff"],
        &["commit", "-am", "two"],
        &["switch", "-c", "side", "HEAD~1"],
        &["checkout", "main", "--", "a.txt"],
        &["commit", "-am", "same"],
        &["merge", "main"],
        &["log"],
        &["show"],
        &["branch", "-v"],
        &["tag", "v1"],
    ] {
        ok(args);
    }
    assert_eq!(s.run_with(&vars, &["push"]).status.code(), Some(128));
    assert_eq!(s.log("s", &["main"]), ["two", "one"]);
}

#[test]
fn a_folder_started_for_a_named_repository_stays_one_when_the_server_is_down() {
    let s = Solo::empty();
    let vars = [("PYN_SERVER", DEAD), ("PYN_REPO", "alice/game")];
    assert!(s.run_with(&vars, &["init"]).status.success());
    let local = s.w.join(".pyn/local_only");
    let untouched = || !local.join("store").exists();
    assert!(untouched());
    let saved = fs::read_to_string(local.join("config.toml")).unwrap();
    assert!(
        saved.contains("alice/game") && saved.contains(DEAD),
        "{saved}"
    );
    s.write("a.txt", "a\n");
    s.ok(&["config", "--global", "user.name", "Sol"]);
    s.ok(&["config", "--global", "user.email", "sol@example.com"]);
    for args in [
        &["status"][..],
        &["commit", "-am", "x"],
        &["branch", "b"],
        &["log"],
    ] {
        let out = s.run_with(&vars, args);
        assert_eq!(
            out.status.code(),
            Some(128),
            "{args:?}: {}",
            text(&out.stdout)
        );
        assert!(untouched(), "{args:?}");
    }
}

#[test]
fn a_clone_whose_server_is_gone_is_still_a_clone() {
    let env = common::start();
    let dir = env.dir("w");
    env.ok(&dir, "alice", &["clone", &env.source(common::REPO), "g"]);
    let g = dir.join("g");
    env.ok(&g, "alice", &["config", "set", "server", DEAD]);
    let gone = [("PYN_SERVER", DEAD)];
    for args in [&["push"][..], &["status"], &["locks"]] {
        let out = env.run_with_vars(&g, "alice", args, "UTC", &gone);
        assert_eq!(out.status.code(), Some(128), "{args:?}");
        assert!(
            text(&out.stderr).contains(DEAD),
            "{args:?}: {}",
            text(&out.stderr)
        );
    }
    let store = fs::read_to_string(g.join(".pyn/local_only/store/config")).unwrap();
    assert!(!store.contains("standalone"), "{store}");
}

#[test]
fn a_server_named_later_takes_a_history_with_the_same_ids() {
    let env = common::start_default_server();
    let s = Solo::new();
    s.ok(&["add", "."]);
    s.commit("hero.png", "1\n", "one");
    s.commit("hero.png", "2\n", "two");
    s.commit("notes.txt", "n\n", "three");
    let ids = s.log("H", &[]);

    env.ok(
        &s.w,
        "alice",
        &["repo", "create", "alice/notes", "--no-policy"],
    );
    s.ok(&["config", "set", "server", &env.url]);
    s.ok(&["config", "set", "repo", "alice/notes"]);
    env.ok(&s.w, "alice", &["push"]);

    let dir = env.dir("c");
    env.ok(&dir, "alice", &["clone", &env.source("alice/notes"), "n"]);
    let log = env.ok(&dir.join("n"), "alice", &["log", "--format=%H"]);
    assert_eq!(log.lines().collect::<Vec<_>>(), ids);
}

#[test]
fn damaged_settings_never_make_it_a_workspace_of_the_users_server() {
    let server = Recorder::start();
    let s = Solo::new();
    s.commit("a.txt", "1\n", "one");
    s.ok(&["config", "set", "--global", "server", &server.url]);
    s.ok(&["config", "set", "--global", "repo", "alice/game"]);
    let vars = [("PYN_TOKEN", "secret")];
    let commands = [
        &["status"][..],
        &["log"],
        &["add", "a.txt"],
        &["commit", "-am", "private"],
        &["push"],
        &["fetch"],
        &["branch", "x"],
        &["diff"],
        &["config", "set", "email", "a@b.c"],
    ];
    let whole = fs::read_to_string(s.config_file()).unwrap();
    s.write("a.txt", "private\n");
    for bad in [
        "local_store = \"fal",
        "local_store = \"true\"\nnew_key = \"x\"\n",
        "local_store = true\n",
        "local_store = \"false\"\n",
        "repo = \"alice/ga",
    ] {
        fs::write(s.config_file(), bad).unwrap();
        for args in commands {
            let out = s.run_with(&vars, args);
            assert_eq!(out.status.code(), Some(128), "{bad:?} {args:?}");
            let err = text(&out.stderr);
            assert!(err.contains("config.toml"), "{bad:?} {args:?}: {err}");
        }
        assert_eq!(fs::read_to_string(s.config_file()).unwrap(), bad);
    }
    // With nothing in it, or no file, the store itself says what the repository is.
    for lost in [false, true] {
        fs::write(s.config_file(), "").unwrap();
        if lost {
            fs::remove_file(s.config_file()).unwrap();
        }
        s.write("a.txt", &format!("private {lost}\n"));
        for args in [&["status"][..], &["log"], &["commit", "-am", "private"]] {
            let out = s.run_with(&vars, args);
            assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        }
        assert_eq!(s.run_with(&vars, &["push"]).status.code(), Some(128));
    }
    assert_eq!(s.log("s", &[]), ["private", "private", "one"]);
    fs::write(s.config_file(), whole).unwrap();
    let head = s.w.join(".pyn/local_only/store/HEAD");
    fs::remove_file(head).unwrap();
    assert_eq!(s.run_with(&vars, &["status"]).status.code(), Some(128));
    assert_eq!(server.seen(), Vec::<String>::new());
}

#[test]
fn a_repository_in_the_environment_is_not_asked_for() {
    let server = Recorder::start();
    let s = Solo::new();
    s.commit("hero.png", "1\n", "one");
    let vars = [
        ("PYN_SERVER", server.url.as_str()),
        ("PYN_REPO", "alice/game"),
        ("PYN_TOKEN", "secret"),
    ];
    for args in [
        &["lock", "hero.png"][..],
        &["unlock", "hero.png"],
        &["locks"],
        &["ls"],
        &["audit"],
        &["verify"],
    ] {
        let out = s.run_with(&vars, args);
        assert_eq!(out.status.code(), Some(128), "{args:?}");
    }
    assert_eq!(server.seen(), Vec::<String>::new());
    s.run_with(&vars, &["--repo", "alice/game", "files"]);
    assert!(!server.seen().is_empty(), "a typed --repo asks");
}

#[test]
fn files_and_get_answer_from_the_last_commit() {
    let s = Solo::new();
    s.write(
        ".pyn/pyn.toml",
        "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"*.png\"]\n",
    );
    s.write("hero.png", "1\n");
    s.write("src/a.txt", "one\n");
    s.ok(&["add", ".pyn/pyn.toml", "hero.png", "src/a.txt"]);
    s.ok(&["commit", "-m", "one"]);
    s.write("src/a.txt", "two\n");
    let listing = s.json(&["files"]);
    let rows: Vec<(&str, &str)> = listing["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| (f["path"].as_str().unwrap(), f["mode"].as_str().unwrap()))
        .collect();
    assert_eq!(
        rows,
        [
            (".pyn/pyn.toml", "exclusive"),
            ("hero.png", "exclusive"),
            ("src/a.txt", "shared")
        ]
    );
    let first = &listing["files"][1];
    assert!(first["lock"].is_null() && first["revision"].is_null());
    assert_eq!(first["file_mode"], "100644");
    assert!(s.ok(&["files"]).contains("hero.png"));
    assert_eq!(s.ok(&["get", "src/a.txt", "--commit", "HEAD"]), "one\n");
    let (code, err) = s.fails(&["get", "nope.txt", "--commit", "HEAD"]);
    assert_eq!(code, 128, "{err}");
}

#[test]
fn what_needs_a_server_has_one_json_code() {
    let s = Solo::new();
    s.commit("a.txt", "x\n", "one");
    for args in [&["whoami"][..], &["locks"], &["lock", "a.txt"]] {
        let out = s.run(&[&["--json"], args].concat());
        assert_eq!(out.status.code(), Some(128), "{args:?}");
        let doc: Value = serde_json::from_str(&text(&out.stdout)).unwrap();
        assert_eq!(doc["error"]["code"], "no_server", "{args:?}: {doc}");
    }
}

#[test]
fn init_reports_user_settings_it_cannot_read() {
    let s = Solo::empty();
    let file = s.root.join("cfg").join("config.toml");
    fs::write(&file, "server = \"http://127.0.0.1:1\n").unwrap();
    let (code, err) = s.fails(&["init"]);
    assert_eq!(code, 128);
    assert!(err.contains(file.to_str().unwrap()), "{err}");
    assert!(!s.w.join(".pyn").exists());
}

#[cfg(unix)]
#[test]
fn settings_are_replaced_whole_and_through_a_link() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let s = Solo::new();
    let real = s.root.join("real.toml");
    fs::write(&real, "").unwrap();
    fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
    symlink(&real, s.root.join("cfg/config.toml")).unwrap();
    s.ok(&["config", "set", "--global", "user", "sol"]);
    assert!(fs::read_to_string(&real).unwrap().contains("sol"));
    assert_eq!(
        fs::metadata(&real).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let link = s.root.join("cfg/config.toml");
    assert!(fs::symlink_metadata(link).unwrap().is_symlink());
    assert_eq!(fs::read_dir(s.root.join("cfg")).unwrap().count(), 1);
}

#[test]
fn a_dropped_commit_is_in_the_reflog_and_a_detached_one_is_named_when_left() {
    let s = Solo::new();
    s.commit("a.txt", "1\n", "one");
    let two = s.commit("a.txt", "2\n", "two");
    let short = |id: &str| id[..10].to_string();

    // As in git the command says nothing of the commit it drops, which the reflog has.
    let said = s.all(&["reset", "--hard", "--yes", "HEAD~1"]);
    assert!(!said.contains(&short(&two)), "{said}");
    s.ok(&["reset", "--hard", "--yes", "HEAD@{1}"]);
    assert_eq!(s.head(), two);
    let said = s.all(&["commit", "--amend", "-m", "second"]);
    assert!(!said.contains(&short(&two)), "{said}");
    assert_eq!(s.log("H", &["-n", "1", "HEAD@{1}"]), [two]);

    // From one detached commit to another, then to a branch.
    s.ok(&["checkout", "HEAD~0"]);
    let lone = s.commit("b.txt", "b\n", "lone");
    assert!(s.all(&["checkout", "main~1"]).contains(&short(&lone)));
    s.ok(&["checkout", &lone]);
    let next = s.commit("b.txt", "bb\n", "next");
    s.ok(&["tag", "-a", "held", "-m", "held"]);
    assert!(!s.all(&["checkout", "main~1"]).contains(&short(&next)));
    s.ok(&["checkout", &lone]);
    assert!(
        !s.all(&["checkout", &next]).contains(&short(&lone)),
        "still reached"
    );
    s.ok(&["switch", "main"]);

    s.ok(&["switch", "-c", "topic", "HEAD~1"]);
    let topic = s.commit("c.txt", "c\n", "topic");
    assert!(!s.all(&["rebase", "main"]).contains(&short(&topic)));
    assert_eq!(s.log("H", &["-n", "1", "topic@{1}"]), [topic]);

    // A forced rename takes the log of the branch it replaces, so that tip is named.
    let topic = s.head();
    s.ok(&["switch", "main"]);
    s.ok(&["branch", "other"]);
    assert!(
        s.all(&["branch", "-M", "other", "topic"])
            .contains(&short(&topic))
    );
}

#[test]
fn a_repository_can_be_disconnected_again() {
    let s = Solo::new();
    s.commit("a.txt", "1\n", "one");
    s.ok(&["config", "set", "server", DEAD]);
    s.ok(&["config", "set", "repo", "alice/notes"]);
    s.write("a.txt", "2\n");
    assert_eq!(s.fails(&["push"]).0, 128);
    s.ok(&["config", "unset", "repo"]);
    s.ok(&["commit", "-am", "two"]);
    assert_eq!(s.changed(), [".pyn/pyn.toml"], "only the untracked policy");
    assert_eq!(s.log("s", &[]), ["two", "one"]);
    assert_eq!(s.fails(&["config", "unset", "repo"]).0, 5);
    assert_eq!(s.fails(&["config", "unset", "nosuch"]).0, 128);
    s.ok(&["config", "set", "--global", "user", "sol"]);
    s.ok(&["config", "unset", "--global", "user"]);
    assert_eq!(s.fails(&["config", "get", "--global", "user"]).0, 128);
}

#[test]
fn a_missing_identity_stops_a_command_before_it_changes_anything() {
    let s = Solo::new();
    s.commit("a.txt", "1\n", "one");
    s.ok(&["switch", "-c", "clash"]);
    s.commit("a.txt", "2\n", "clash");
    s.ok(&["switch", "-c", "clean", "main"]);
    s.commit("b.txt", "b\n", "clean");
    s.ok(&["switch", "main"]);
    s.commit("a.txt", "3\n", "main");
    s.ok(&["config", "--unset", "user.name"]);
    s.ok(&["config", "--unset", "user.email"]);
    let committer = [
        ("GIT_COMMITTER_NAME", "Cy"),
        ("GIT_COMMITTER_EMAIL", "cy@example.com"),
    ];
    let before = s.head();
    let still = || {
        assert_eq!((s.head(), s.branch()), (before.clone(), "main".to_string()));
        assert_eq!(s.json(&["status"])["counts"]["staged"], 0);
        assert!(!s.w.join(".pyn/local_only/state/merge.toml").exists());
    };
    for vars in [&committer[..], &[]] {
        for args in [
            &["merge", "clash"][..],
            &["merge", "--no-commit", "clean"],
            &["merge", "clean"],
            &["revert", "--no-edit", "HEAD"],
        ] {
            let out = s.run_with(vars, args);
            assert_eq!(out.status.code(), Some(128), "{args:?}");
            still();
            assert_eq!(s.changed(), [".pyn/pyn.toml"], "{args:?}");
        }
    }
    for args in [&["rebase", "main", "clean"][..], &["cherry-pick", "clean"]] {
        assert_eq!(s.fails(args).0, 128, "{args:?}");
        still();
    }
    s.write("a.txt", "4\n");
    for vars in [&committer[..], &[]] {
        for args in [
            &["commit", "-am", "x"][..],
            &["commit", "-am", "x", "--date", "@5 +0000"],
        ] {
            assert_eq!(s.run_with(vars, args).status.code(), Some(128), "{args:?}");
            still();
        }
    }
    assert_eq!(s.fails(&["commit", "-a", "--amend", "--no-edit"]).0, 128);
    still();
    let bad = s.run_with(&committer, &["commit", "-am", "x", "--author", "nobody"]);
    assert_eq!(bad.status.code(), Some(128));
    still();
    // A whole --author leaves nothing for the configuration to say.
    let mut vars = committer.to_vec();
    vars.push(("GIT_AUTHOR_DATE", "@1700000000 +0000"));
    let out = s.run_with(&vars, &["commit", "-am", "x", "--author", "Z <z@z>"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(s.log("an <%ae> %at %cn", &[])[0], "Z <z@z> 1700000000 Cy");
    s.ok(&["rebase", "HEAD~1"]);
}

#[test]
fn a_merge_and_a_revert_are_by_the_author_git_would_name() {
    let s = Solo::new();
    s.commit("a.txt", "1\n", "one");
    s.ok(&["switch", "-c", "side"]);
    s.commit("b.txt", "b\n", "side");
    s.commit("a.txt", "side\n", "clash");
    s.ok(&["switch", "main"]);
    s.commit("c.txt", "c\n", "main");
    let vars = [
        ("GIT_AUTHOR_NAME", "Ana"),
        ("GIT_AUTHOR_EMAIL", "ana@example.com"),
    ];
    let by = |args: &[&str], code: i32| {
        assert_eq!(
            s.run_with(&vars, args).status.code(),
            Some(code),
            "{args:?}"
        );
        s.log("an %cn", &[])[0].clone()
    };
    assert_eq!(by(&["merge", "side~1"], 0), "Ana Sol Reyes");
    assert_eq!(by(&["revert", "--no-edit", "HEAD~1"], 0), "Ana Sol Reyes");
    s.commit("a.txt", "main\n", "clash here");
    by(&["merge", "side"], 1);
    s.write("a.txt", "both\n");
    s.ok(&["add", "a.txt"]);
    assert_eq!(by(&["commit", "-m", "joined"], 0), "Ana Sol Reyes");
}

/// A repository with no server that was pushed to one and whose `repo` setting was then deleted by hand, on a commit
/// made somewhere else and never checked out here.
#[test]
fn a_pushed_repository_stays_connected_and_never_loops_when_the_setting_is_deleted() {
    let env = common::start_default_server();
    let s = Solo::new();
    s.ok(&["add", "."]);
    let first = s.commit("a.txt", "1\n", "one");
    s.commit("a.txt", "2\n", "two");
    s.commit("hero.png", "art\n", "three");
    env.ok(
        &s.w,
        "alice",
        &["repo", "create", "alice/notes", "--no-policy"],
    );
    s.ok(&["config", "set", "server", &env.url]);
    s.ok(&["config", "set", "repo", "alice/notes"]);
    env.ok(&s.w, "alice", &["push"]);
    let other = env.dir("c");
    env.ok(&other, "alice", &["clone", &env.source("alice/notes"), "n"]);
    let other = other.join("n");
    fs::write(other.join("a.txt"), "theirs\n").unwrap();
    env.ok(&other, "alice", &["commit", "-am", "theirs"]);
    env.ok(&other, "alice", &["push"]);
    env.ok(&s.w, "alice", &["fetch"]);

    let settings = fs::read_to_string(s.config_file()).unwrap();
    assert_eq!(s.fails(&["config", "unset", "repo"]).0, 128);
    assert_eq!(fs::read_to_string(s.config_file()).unwrap(), settings);

    let edited = settings.replace("alice/notes", "");
    assert!(edited.contains("repo = \"\""), "{edited}");
    fs::write(s.config_file(), edited).unwrap();
    assert!(s.changed().is_empty(), "{:?}", s.changed());
    s.write("a.txt", "scratch\n");
    assert_eq!(s.ok(&["diff", "--numstat"]).trim(), "1\t1\ta.txt");
    s.ok(&["checkout", "--", "a.txt"]);
    assert_eq!(s.read("a.txt"), "2\n");
    s.write("a.txt", "scratch\n");
    s.ok(&["restore", "."]);
    assert_eq!(s.read("a.txt"), "2\n");
    s.ok(&["switch", "-c", "q", "HEAD~2"]);
    assert_eq!(s.read("a.txt"), "1\n");
    s.ok(&["switch", "main"]);
    assert_eq!(s.read("hero.png"), "art\n");
    s.ok(&["checkout", "HEAD~2", "--", "a.txt"]);
    assert_eq!(s.read("a.txt"), "1\n");
    s.ok(&["reset", "--hard", "--yes", "HEAD~2"]);
    assert_eq!(s.head(), first);
    s.ok(&["commit", "--amend", "-m", "uno"]);

    // The content of the fetched commit is only on the server.
    let before = s.head();
    let (code, err) = s.fails(&["switch", "--detach", "origin/main"]);
    assert_eq!(code, 128);
    assert!(
        err.contains("a.txt") && err.contains("config set repo"),
        "{err}"
    );
    assert_eq!((s.head(), s.branch()), (before, "main".to_string()));
    assert_eq!(s.read("a.txt"), "1\n");
    s.ok(&["config", "set", "repo", "alice/notes"]);
    env.ok(&s.w, "alice", &["switch", "--detach", "origin/main"]);
    assert_eq!(s.read("a.txt"), "theirs\n");
}

#[test]
fn a_refused_first_push_names_the_way_back_and_a_merge_made_after_naming_is_taken() {
    let env = common::start_default_server();
    let s = Solo::new();
    s.commit("a.txt", "1\n", "one");
    let make = |name: &str, extra: &[&str]| {
        let args = [&["repo", "create", name][..], extra].concat();
        env.ok(&s.w, "alice", &args);
    };
    make("alice/started", &[]);
    make("alice/empty", &["--no-policy"]);
    s.ok(&["config", "set", "server", &env.url]);

    // A repository that has a history of its own.
    s.ok(&["config", "set", "repo", "alice/started"]);
    let err = env.fails(&s.w, "alice", &["push", "-u", "origin", "main"]);
    assert!(err.contains("config unset repo"), "{err}");
    s.ok(&["config", "unset", "repo"]);

    // A merge made after the repository was named goes in the first push whole.
    s.ok(&["switch", "-c", "side"]);
    s.commit("b.txt", "b\n", "side");
    s.ok(&["switch", "main"]);
    s.commit("a.txt", "2\n", "two");
    s.ok(&["config", "set", "repo", "alice/empty"]);
    env.ok(&s.w, "alice", &["merge", "side"]);
    env.ok(&s.w, "alice", &["push"]);
    let log = env.ok(&s.w, "alice", &["log", "--format=%s"]);
    assert_eq!(log.lines().count(), 4, "{log}");
}

#[test]
fn a_command_on_the_workspaces_repository_never_falls_back_to_the_users() {
    let server = Recorder::start();
    let s = Solo::new();
    s.ok(&["config", "set", "--global", "server", &server.url]);
    s.ok(&["config", "set", "--global", "repo", "alice/game"]);
    let vars = [("PYN_TOKEN", "secret")];
    let commands = [
        &["member", "set", "bob", "reader"][..],
        &["member", "list"],
        &["role", "list"],
        &["webhook", "list"],
        &["invite", "list"],
        &["team", "access"],
        &["token", "create", "ci", "--permissions", "contents:read"],
    ];
    let refused = || {
        for args in commands {
            let out = s.run_with(&vars, args);
            assert_eq!(out.status.code(), Some(128), "{args:?}");
        }
        assert_eq!(server.seen(), Vec::<String>::new());
    };
    refused();
    // A clone whose settings are damaged, with no store of its own to say what it is.
    fs::remove_dir_all(s.w.join(".pyn/local_only/store")).unwrap();
    fs::write(s.config_file(), "repo = \"alice/no").unwrap();
    refused();
    s.run_with(&vars, &["--repo", "alice/game", "member", "list"]);
    assert_eq!(server.seen().len(), 1);
    // A token that names its repositories, or is for none, does not depend on the workspace.
    let token = ["token", "create", "ci", "--permissions"];
    s.run_with(
        &vars,
        &[&token[..], &["contents:read", "--repos", "alice/x"]].concat(),
    );
    s.run_with(&vars, &[&token[..], &["account_locks:read"]].concat());
    assert_eq!(server.seen().len(), 3);

    // The user's own settings can still be read and set there.
    s.ok(&["config", "set", "--global", "user", "sol"]);
    assert!(s.ok(&["config", "list", "--global"]).contains("sol"));
    s.ok(&["config", "get", "--global", "user"]);
    s.ok(&["config", "unset", "--global", "user"]);
    s.ok(&["version"]);
    assert_eq!(s.fails(&["config", "list"]).0, 128);
}

#[test]
fn a_clone_keeps_its_repository() {
    let env = common::start();
    let dir = env.dir("w");
    env.ok(&dir, "alice", &["clone", &env.source(common::REPO), "g"]);
    let g = dir.join("g");
    let before = fs::read_to_string(g.join(".pyn/local_only/config.toml")).unwrap();
    env.fails(&g, "alice", &["config", "unset", "repo"]);
    let after = fs::read_to_string(g.join(".pyn/local_only/config.toml")).unwrap();
    assert_eq!(after, before);
}

#[test]
fn a_rebase_with_no_server_keeps_uncommitted_changes() {
    let s = Solo::new();
    s.ok(&["add", "."]);
    s.commit("a.txt", "1\n", "one");
    s.commit("k.txt", "k\n", "keep");
    s.ok(&["switch", "-c", "topic"]);
    s.commit("b.txt", "b\n", "topic");
    s.ok(&["switch", "main"]);
    let main = s.commit("a.txt", "2\n", "two");
    s.write("k.txt", "edited\n");
    s.write("new.txt", "new\n");
    s.ok(&["add", "new.txt"]);
    let untouched = |branch: &str| {
        assert_eq!(s.branch(), branch);
        assert_eq!(s.read("k.txt"), "edited\n");
        assert_eq!(s.read("new.txt"), "new\n");
    };
    assert_eq!(s.fails(&["rebase", "main", "topic"]).0, 1);
    untouched("main");
    assert_eq!(s.fails(&["rebase", "--autostash", "main", "nosuch"]).0, 128);
    untouched("main");
    // Nobody to commit as: refused with the changes where they were.
    s.ok(&["config", "--unset", "user.name"]);
    assert_eq!(s.fails(&["rebase", "--autostash", "main", "topic"]).0, 128);
    untouched("main");
    assert_eq!(s.head(), main);
    s.ok(&["config", "user.name", "Sol Reyes"]);
    s.ok(&["config", "rebase.autoStash", "true"]);
    s.ok(&["rebase", "main", "topic"]);
    untouched("topic");
    assert_eq!(s.log("s", &[]), ["topic", "two", "keep", "one"]);
    assert_eq!(s.changed(), ["k.txt", "new.txt"]);
}

#[test]
fn the_unborn_branch_takes_a_new_case_and_never_the_name_head() {
    let s = Solo::new();
    for args in [
        &["branch", "-m", "head"][..],
        &["branch", "-M", "Head"],
        &["switch", "-c", "HEAD/x"],
    ] {
        assert_eq!(s.fails(args).0, 128, "{args:?}");
        assert_eq!(s.branch(), "main");
    }
    s.ok(&["branch", "-m", "Main"]);
    let first = s.commit("a.txt", "1\n", "one");
    assert_eq!(s.ok(&["branch"]).trim(), "* Main");
    s.commit("a.txt", "2\n", "two");
    s.ok(&["branch", "-M", "main"]);
    assert_eq!(s.ok(&["branch"]).trim(), "* main");
    assert_eq!(s.log("s", &[]), ["two", "one"]);
    s.ok(&["checkout", &first]);
    s.ok(&["switch", "main"]);
    assert_eq!(s.log("s", &[]), ["two", "one"]);
}

#[test]
fn a_stash_with_no_server_takes_every_change_and_gives_it_back() {
    let s = Solo::new();
    s.ok(&["add", "."]);
    s.commit("a.txt", "1\n2\n3\n", "one");
    s.commit("docs/gone.txt", "g\n", "two");
    s.write("a.txt", "staged\n2\n3\n");
    s.write("src/new.txt", "new\n");
    s.ok(&["add", "a.txt", "src/new.txt"]);
    s.write("a.txt", "staged\n2\nedited\n");
    s.write("notes/own.txt", "untracked\n");
    fs::remove_file(s.w.join("docs").join("gone.txt")).unwrap();
    let before = s.ok(&["status", "--porcelain"]);

    s.ok(&["stash", "push", "-u", "-m", "half done"]);
    assert_eq!(s.ok(&["status", "--porcelain"]), "");
    assert_eq!(s.read("a.txt"), "1\n2\n3\n");
    assert_eq!(s.read("docs/gone.txt"), "g\n");
    assert!(!s.w.join("notes").exists() && !s.w.join("src").exists());
    let listed = s.ok(&["stash", "list"]);
    assert_eq!(listed, "stash@{0}: On main: half done\n");

    s.ok(&["stash", "pop", "--index"]);
    assert_eq!(s.ok(&["status", "--porcelain"]), before);
    assert_eq!(s.read("a.txt"), "staged\n2\nedited\n");
    assert_eq!(s.read("src/new.txt"), "new\n");
    assert_eq!(s.read("notes/own.txt"), "untracked\n");
    assert_eq!(s.ok(&["stash", "list"]), "");

    // A conflict keeps the entry.
    s.ok(&["stash", "-u"]);
    s.commit("a.txt", "other\n2\n3\n", "three");
    assert_eq!(s.fails(&["stash", "pop"]).0, 1);
    assert!(s.read("a.txt").contains("<<<<<<< Updated upstream"));
    assert_eq!(s.ok(&["stash", "list"]).lines().count(), 1);
    s.ok(&["stash", "drop"]);
}

#[test]
fn a_solo_repository_is_published_with_remote_add_and_one_push_with_the_same_ids() {
    let env = common::start_default_server();
    let s = Solo::new();
    s.commit("hero.png", "1\n", "one");
    s.commit("hero.png", "2\n", "two");
    s.ok(&["switch", "-c", "side"]);
    s.commit(
        ".pyn/pyn.toml",
        "[meta]\ndefault = \"exclusive\"\n",
        "policy",
    );
    s.commit("hero.png", "3\n", "three");
    s.commit("hero.png", "4\n", "four");
    s.ok(&["switch", "main"]);
    s.commit("notes.txt", "n\n", "notes");
    s.ok(&["merge", "side"]);
    s.commit("hero.png", "5\n", "five");
    let ids = s.log("H", &[]);
    assert_eq!(s.ok(&["remote"]), "");

    let url = env.source("alice/notes");
    env.ok(
        &s.w,
        "alice",
        &["remote", "add", "--create-on-server", "origin", &url],
    );
    assert_eq!(
        env.ok(&s.w, "alice", &["remote", "get-url", "origin"])
            .trim(),
        url
    );
    assert_eq!(
        env.run(&s.w, "alice", &["remote", "add", "origin", &url])
            .status
            .code(),
        Some(3)
    );
    assert!(s.is_local(), "the remote is only recorded");
    env.ok(&s.w, "alice", &["push", "-u", "origin", "main"]);
    assert!(!s.is_local(), "the first push connects it");

    let dir = env.dir("c");
    env.ok(&dir, "alice", &["clone", &url, "n"]);
    let log = env.ok(&dir.join("n"), "alice", &["log", "--format=%H"]);
    let (mut got, mut want) = (log.lines().map(String::from).collect::<Vec<_>>(), ids);
    assert_eq!(got[0], want[0], "same tip");
    let parents = |dir: &Path| {
        let out = env.ok(dir, "alice", &["log", "--format=%H %P"]);
        let mut lines: Vec<String> = out.lines().map(String::from).collect();
        lines.sort();
        lines
    };
    assert_eq!(parents(&dir.join("n")), parents(&s.w), "same parents");
    got.sort();
    want.sort();
    assert_eq!(got, want);
}

#[test]
fn a_remote_that_cannot_be_reached_leaves_the_repository_local() {
    let s = Solo::new();
    s.commit("a.txt", "1\n", "one");
    let url = format!("{DEAD}/alice/notes");
    s.ok(&["remote", "add", "origin", &url]);
    assert_eq!(s.ok(&["remote", "get-url", "origin"]).trim(), url);
    assert_eq!(s.ok(&["remote"]).trim(), "origin");
    s.fails(&["push", "-u", "origin", "main"]);
    assert!(s.is_local());
    s.commit("a.txt", "2\n", "two");
    assert_eq!(s.log("s", &[]).len(), 2);
    assert_eq!(s.ok(&["remote", "get-url", "origin"]).trim(), url);
}

#[test]
fn a_first_push_the_server_refuses_leaves_the_repository_local() {
    let env = common::start_default_server();
    let s = Solo::new();
    s.commit("a.txt", "1\n", "one");
    let url = env.source("alice/missing");
    env.ok(
        &s.w,
        "alice",
        &["remote", "add", "--no-create-on-server", "origin", &url],
    );
    env.fails(&s.w, "alice", &["push", "-u", "origin", "main"]);
    assert!(s.is_local());
    s.commit("a.txt", "2\n", "two");
    assert_eq!(s.ok(&["remote", "get-url", "origin"]).trim(), url);
}

#[test]
fn a_bare_first_push_that_fails_records_no_upstream() {
    let env = common::start_with_upload_cap(1 << 20);
    let s = Solo::new();
    for i in 0..4u8 {
        let big: String = (0..600 << 10)
            .map(|n| (b'a' + (n as u8 ^ i) % 26) as char)
            .collect();
        s.commit(&format!("part{i}.txt"), &big, "big");
    }
    let url = env.source("alice/game");
    env.ok(
        &s.w,
        "alice",
        &["remote", "add", "--no-create-on-server", "origin", &url],
    );
    let err = env.fails(&s.w, "alice", &["push"]);
    assert!(err.contains("storage limit"), "{err}");
    assert!(!s.follows());
    assert!(s.is_local());
}

#[test]
fn a_first_push_that_sent_one_branch_connects_though_another_is_refused() {
    let env = common::start_default_server();
    let s = Solo::new();
    s.commit("a.txt", "1\n", "one");
    s.ok(&["switch", "-c", "side"]);
    s.commit("b.txt", "1\n", "side");
    s.ok(&["switch", "main"]);
    s.commit("a.txt", "2\n", "two");
    let url = env.source("alice/notes");
    env.ok(
        &s.w,
        "alice",
        &["remote", "add", "--create-on-server", "origin", &url],
    );
    let out = env.run(
        &s.w,
        "alice",
        &["push", "-u", "origin", "main", "side:main"],
    );
    assert!(!out.status.success());
    assert!(!s.is_local(), "{}", text(&out.stderr));
    assert!(s.follows());
}

#[test]
fn a_push_naming_a_missing_branch_sends_nothing() {
    let env = common::start_default_server();
    let s = Solo::new();
    s.commit("a.txt", "1\n", "one");
    let url = env.source("alice/notes");
    env.ok(
        &s.w,
        "alice",
        &["remote", "add", "--create-on-server", "origin", &url],
    );
    let out = env.run(&s.w, "alice", &["push", "origin", "main", "nosuch"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(s.is_local());
    assert!(!s.follows());
}

#[test]
fn a_push_reports_every_refused_branch() {
    let env = common::start_default_server();
    let s = Solo::new();
    s.commit("a.txt", "1\n", "one");
    s.ok(&["switch", "-c", "side"]);
    s.commit("b.txt", "1\n", "side");
    s.ok(&["switch", "main"]);
    s.ok(&["switch", "-c", "other"]);
    s.commit("c.txt", "1\n", "other");
    s.ok(&["switch", "main"]);
    s.commit("a.txt", "2\n", "two");
    let url = env.source("alice/notes");
    env.ok(
        &s.w,
        "alice",
        &["remote", "add", "--create-on-server", "origin", &url],
    );
    let out = env.run(
        &s.w,
        "alice",
        &["push", "origin", "main", "side:main", "other:main"],
    );
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(text(&out.stderr).matches("[rejected]").count(), 2);
}

#[test]
fn a_push_that_exits_early_or_fails_writes_nothing() {
    let s = Solo::new();
    s.commit("a.txt", "1\n", "one");
    s.ok(&["remote", "add", "origin", &format!("{DEAD}/alice/notes")]);
    let settings = fs::read_to_string(s.config_file()).unwrap();
    let code = s.run(&["push", "--push-option", "x", "-u", "origin", "main"]);
    assert_eq!(code.status.code(), Some(129), "{}", text(&code.stderr));
    s.fails(&["push", "-u", "origin", "main"]);
    assert_eq!(fs::read_to_string(s.config_file()).unwrap(), settings);
    let approvals = fs::read_to_string(s.root.join("cfg/approvals.toml")).unwrap_or_default();
    assert!(!approvals.contains("127.0.0.1:1"), "{approvals}");
    assert!(s.is_local());
}

#[test]
fn a_push_that_only_deletes_leaves_the_repository_local() {
    let env = common::start_default_server();
    let s = Solo::new();
    s.commit("a.txt", "1\n", "one");
    s.ok(&["switch", "-c", "side"]);
    s.commit("b.txt", "b\n", "side");
    s.ok(&["switch", "main"]);
    env.ok(
        &s.w,
        "alice",
        &["repo", "create", "alice/notes", "--no-policy"],
    );
    s.ok(&["config", "set", "server", &env.url]);
    s.ok(&["config", "set", "repo", "alice/notes"]);
    env.ok(&s.w, "alice", &["push", "-u", "origin", "main"]);
    env.ok(&s.w, "alice", &["push", "origin", "side"]);
    let settings = fs::read_to_string(s.config_file()).unwrap();
    fs::write(s.config_file(), settings.replace("alice/notes", "")).unwrap();

    env.ok(
        &s.w,
        "alice",
        &[
            "remote",
            "add",
            "--no-create-on-server",
            "origin",
            &env.source("alice/notes"),
        ],
    );
    env.ok(&s.w, "alice", &["push", "origin", ":side"]);
    assert!(s.ok(&["remote"]).contains("origin"));
    let after = fs::read_to_string(s.config_file()).unwrap();
    assert!(after.contains("repo = \"\""), "{after}");
}

#[test]
fn the_pending_remote_takes_a_new_address_and_keeps_its_name() {
    let s = Solo::new();
    let url = format!("{DEAD}/alice/notes");
    s.ok(&["remote", "add", "origin", &url]);
    let moved = format!("{DEAD}/alice/other");
    s.ok(&["remote", "set-url", "origin", &moved]);
    assert_eq!(s.ok(&["remote", "get-url", "origin"]).trim(), moved);
    assert_eq!(
        s.fails(&["remote", "set-url", "origin", &url, "nomatch"]).0,
        128
    );
    s.ok(&["remote", "set-url", "origin", &url, "alice/other"]);
    assert_eq!(s.ok(&["remote", "get-url", "origin"]).trim(), url);
    assert_eq!(
        s.fails(&["remote", "set-url", "--push", "origin", &url]).0,
        129
    );
    assert_eq!(s.fails(&["remote", "set-url", "upstream", &url]).0, 2);
    assert_eq!(s.fails(&["remote", "rename", "origin", "up"]).0, 129);
    assert_eq!(s.fails(&["remote", "rename", "up", "down"]).0, 2);
    assert_eq!(s.ok(&["remote"]).trim(), "origin");
    assert!(s.is_local());
}

#[test]
fn removing_the_remote_undoes_a_pending_one() {
    let s = Solo::new();
    s.ok(&["remote", "add", "origin", &format!("{DEAD}/alice/notes")]);
    s.ok(&["remote", "remove", "origin"]);
    assert_eq!(s.ok(&["remote"]), "");
    assert_eq!(s.fails(&["remote", "get-url", "origin"]).0, 2);
    assert!(s.is_local());
}

#[test]
fn init_with_a_repository_the_server_does_not_create_keeps_it_named() {
    let env = common::start_default_server();
    let dir = env.dir("named");
    let url = env.url.clone();
    env.ok(
        &dir,
        "alice",
        &[
            "--server",
            &url,
            "--repo",
            "alice/later",
            "init",
            "--no-create-on-server",
        ],
    );
    let settings = fs::read_to_string(dir.join(".pyn/local_only/config.toml")).unwrap();
    assert!(settings.contains("alice/later"), "{settings}");
    let said = env.run(&dir, "alice", &["status"]);
    assert!(
        !text(&said.stderr).contains("local repository"),
        "{}",
        text(&said.stderr)
    );
}

#[cfg(unix)]
#[test]
fn get_commit_to_a_file_replaces_a_link_there() {
    let s = Solo::new();
    s.commit("a.txt", "one\n", "one");
    let target = s.root.join("target.txt");
    fs::write(&target, "keep").unwrap();
    let out = s.root.join("out.txt");
    std::os::unix::fs::symlink(&target, &out).unwrap();
    s.ok(&[
        "get",
        "a.txt",
        "--commit",
        "HEAD",
        "-o",
        out.to_str().unwrap(),
    ]);
    assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
    assert!(!fs::symlink_metadata(&out).unwrap().file_type().is_symlink());
    assert_eq!(fs::read_to_string(&out).unwrap(), "one\n");
}

#[test]
fn restore_without_a_server_removes_what_the_source_lacks() {
    let s = Solo::new();
    s.write("a.txt", "a\n");
    s.ok(&["add", "a.txt"]);
    s.ok(&["commit", "-m", "one"]);
    s.ok(&["tag", "one"]);
    s.write("b.txt", "b\n");
    s.ok(&["add", "b.txt"]);
    s.ok(&["commit", "-m", "two"]);
    s.write("untracked.txt", "u\n");
    s.ok(&["restore", "--source", "one", "."]);
    assert!(!s.w.join("b.txt").exists());
    assert!(s.w.join("untracked.txt").exists());
    // `checkout <commit> -- <path>` still adds and changes only.
    s.fails(&["checkout", "one", "--", "b.txt"]);
}
