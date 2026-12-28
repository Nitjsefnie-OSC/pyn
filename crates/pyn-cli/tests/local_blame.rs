//! `pyn blame` and `pyn annotate` in a pyn workspace, compared with real git over the same store: the store is a git
//! repository, so `git blame` on it is the oracle. Contents the store lacks come from the server; exclusive files add the
//! revision column.

use crate::common;
use crate::gitsrv::{git, path_env};
use crate::oracle::blame_lines;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::{Env, REPO, start};
use tempfile::{TempDir, tempdir};

struct Solo {
    _tmp: TempDir,
    root: PathBuf,
    w: PathBuf,
}

impl Solo {
    fn new() -> Self {
        let tmp = tempdir().unwrap();
        let root = pyn_git::canonicalize(tmp.path()).unwrap();
        let w = root.join("w");
        for dir in ["home", "cfg", "w"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let s = Solo { _tmp: tmp, root, w };
        s.ok(&["init"]);
        s.ok(&["config", "user.name", "Sol Reyes"]);
        s.ok(&["config", "user.email", "sol@example.com"]);
        s
    }

    fn pyn(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_pyn"))
            .args(args)
            .current_dir(&self.w)
            .env_clear()
            .env("PATH", path_env())
            .env("HOME", self.root.join("home"))
            .env("PYN_CONFIG_DIR", self.root.join("cfg"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("TZ", "UTC")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.pyn(args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn write(&self, path: &str, text: &str) {
        let file = self.w.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }

    fn commit(&self, message: &str) {
        self.ok(&["add", "-A"]);
        self.ok(&["commit", "-m", message]);
    }

    /// `git blame` over the store, with the workspace as the work tree.
    fn oracle(&self, cmd: &str, args: &[&str]) -> Output {
        oracle_in(&self.w, &self.root.join("home"), cmd, args)
    }

    fn same(&self, cmd: &str, args: &[&str]) {
        let want = self.oracle(cmd, args);
        let got = self.pyn(&[&[cmd], args].concat());
        assert_eq!(got.status.code(), want.status.code(), "{cmd} {args:?}");
        // oracle-text: allowed blame's output is git's own layout, compared past the id width, which changes between git versions
        assert_eq!(
            blame_lines(&crate::git_blame::mask_times(&got.stdout)),
            blame_lines(&crate::git_blame::mask_times(&want.stdout)),
            "{cmd} {args:?}"
        );
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn oracle_in(ws: &Path, home: &Path, cmd: &str, args: &[&str]) -> Output {
    oracle_at(ws, ws, home, cmd, args)
}

fn oracle_at(ws: &Path, cwd: &Path, home: &Path, cmd: &str, args: &[&str]) -> Output {
    let store = ws.join(".pyn/local_only/store");
    git(cwd)
        .env("TZ", "UTC")
        .env("GIT_CONFIG_GLOBAL", home.join(".gitconfig"))
        .arg("--git-dir")
        .arg(&store)
        .arg("--work-tree")
        .arg(ws)
        .arg(cmd)
        .args(args)
        .output()
        .unwrap()
}

fn body(n: usize) -> Vec<String> {
    (1..=n).map(|i| format!("line {i}")).collect()
}

fn lines(v: &[String]) -> String {
    v.iter().map(|l| format!("{l}\n")).collect()
}

/// Edits, a rename, a branch with a merge, a copied block, a tag and a branch name.
fn history(s: &Solo) {
    let mut l = body(12);
    s.write("a.txt", &lines(&l));
    s.commit("one");
    l.insert(3, "inserted".into());
    l[8] = "changed".into();
    s.write("a.txt", &lines(&l));
    s.commit("two");
    s.ok(&["tag", "v1"]);
    s.ok(&["branch", "side"]);
    s.ok(&["switch", "side"]);
    l[1] = "side edit".into();
    s.write("a.txt", &lines(&l));
    s.commit("side");
    s.ok(&["switch", "main"]);
    let mut m = l.clone();
    m[1] = "line 2".into();
    m[10] = "main edit".into();
    s.write("a.txt", &lines(&m));
    s.commit("main edit");
    s.ok(&["merge", "side", "-m", "merge side"]);
    s.ok(&["mv", "a.txt", "b.txt"]);
    s.commit("rename");
    let copied: Vec<String> = fs::read_to_string(s.w.join("b.txt"))
        .unwrap()
        .lines()
        .take(6)
        .map(str::to_string)
        .collect();
    s.write("c.txt", &lines(&copied));
    s.commit("copy");
}

#[test]
fn every_layout_and_option_is_git_blame_over_the_store() {
    let s = Solo::new();
    history(&s);
    for args in [
        &["b.txt"][..],
        &["-L", "2,5", "b.txt"],
        &["-L", "/inserted/,+2", "b.txt"],
        &["-w", "b.txt"],
        &["-C", "-C", "c.txt"],
        &["-M", "b.txt"],
        &["-p", "b.txt"],
        &["--line-porcelain", "b.txt"],
        &["--incremental", "b.txt"],
        &["-e", "-f", "-n", "b.txt"],
        &["-s", "b.txt"],
        &["-l", "-t", "b.txt"],
        &["--root", "b.txt"],
        &["--date=short", "b.txt"],
        &["--first-parent", "b.txt"],
        &["v1", "--", "b.txt"],
        &["side", "--", "a.txt"],
        &["HEAD~2", "--", "a.txt"],
        &["v1..HEAD", "--", "b.txt"],
        &["--reverse", "v1..HEAD", "--", "a.txt"],
        &["--", "b.txt"],
        &["nosuch.txt"],
        &["-L", "99", "b.txt"],
    ] {
        s.same("blame", args);
    }
    s.same("annotate", &["b.txt"]);
    s.same("annotate", &["-L", "3,4", "b.txt"]);
}

#[test]
fn uncommitted_lines_and_a_detached_head_read_as_git_does() {
    let s = Solo::new();
    history(&s);
    let mut text = fs::read_to_string(s.w.join("b.txt")).unwrap();
    text.push_str("not committed\n");
    s.write("b.txt", &text);
    s.same("blame", &["b.txt"]);
    s.same("blame", &["-p", "b.txt"]);
    s.write("new.txt", "fresh\n");
    s.ok(&["add", "new.txt"]);
    let fresh = s.ok(&["blame", "new.txt"]);
    assert!(
        fresh.contains("Not Committed Yet") && fresh.starts_with("00000000"),
        "{fresh}"
    );
    s.write("contents.txt", "x\n");
    s.same("blame", &["--contents", "contents.txt", "b.txt"]);
    s.ok(&["restore", "b.txt"]);
    s.ok(&["switch", "--detach", "HEAD~1"]);
    s.same("blame", &["b.txt"]);
    s.same("blame", &["v1", "--", "a.txt"]);
}

#[test]
fn blame_settings_come_from_the_git_configuration() {
    let s = Solo::new();
    history(&s);
    fs::write(
        s.root.join("home/.gitconfig"),
        "[blame]\n\tshowEmail = true\n\tblankBoundary = true\n",
    )
    .unwrap();
    s.same("blame", &["b.txt"]);
}

#[test]
fn a_subfolder_names_paths_from_where_it_runs() {
    let s = Solo::new();
    s.write("dir/f.txt", "a\nb\n");
    s.commit("one");
    let got = Command::new(env!("CARGO_BIN_EXE_pyn"))
        .args(["blame", "f.txt"])
        .current_dir(s.w.join("dir"))
        .env_clear()
        .env("PATH", path_env())
        .env("HOME", s.root.join("home"))
        .env("PYN_CONFIG_DIR", s.root.join("cfg"))
        .env("TZ", "UTC")
        .output()
        .unwrap();
    let want = oracle_at(
        &s.w,
        &s.w.join("dir"),
        &s.root.join("home"),
        "blame",
        &["f.txt"],
    );
    assert!(got.status.success(), "{}", text(&got.stderr));
    // oracle-text: allowed blame's output is git's own layout, compared past the id width, which changes between git versions
    assert_eq!(
        blame_lines(&got.stdout),
        blame_lines(&want.stdout),
        "{}",
        text(&want.stderr)
    );
}

#[test]
fn outside_a_repository_it_is_refused() {
    let tmp = tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_pyn"))
        .args(["blame", "x"])
        .current_dir(tmp.path())
        .env_clear()
        .env("PATH", path_env())
        .env("HOME", tmp.path())
        .env("PYN_CONFIG_DIR", tmp.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
}

fn clone(env: &Env, extra: &[&str]) -> PathBuf {
    let ws = env.dir("ws");
    let source = env.source(REPO);
    let mut args = vec!["clone"];
    args.extend(extra);
    args.extend([source.as_str(), ws.to_str().unwrap()]);
    env.ok(&env.dir("home"), "alice", &args);
    pyn_git::canonicalize(&ws).unwrap()
}

fn seeded() -> Env {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one\ntwo\nthree\n", None);
    env.seed("alice", "Source/a.cpp", "one\n2\nthree\nfour\n", Some(1));
    env.seed(
        "alice",
        "Source/a.cpp",
        "one\n2\nthree\nfour\nfive\n",
        Some(2),
    );
    env.seed("alice", "Content/m.umap", "a\nb\n", None);
    env.seed("alice", "Content/m.umap", "a\nB\nc\n", Some(1));
    env.seed("alice", "Content/m.umap", "a\nB\nc\nd\n", Some(2));
    env
}

fn pyn_out(env: &Env, ws: &Path, vars: &[(&str, &str)], args: &[&str]) -> Output {
    env.run_with_vars(ws, "alice", args, "UTC", vars)
}

fn objects_asked(env: &Env) -> usize {
    env.take_requests()
        .iter()
        .filter(|r| r.starts_with("GET ") && r.contains("/objects/"))
        .count()
}

#[test]
fn older_contents_are_fetched_once_and_kept() {
    let env = seeded();
    let ws = clone(&env, &["--local-store"]);
    let home = env.dir("home");
    let first = oracle_in(&ws, &home, "blame", &["Source/a.cpp"]);
    assert!(!first.status.success(), "the store should lack old content");
    env.take_requests();
    let out = pyn_out(&env, &ws, &[], &["blame", "Source/a.cpp"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let asked = objects_asked(&env);
    assert!((1..=3).contains(&asked), "{asked} object requests");
    let want = oracle_in(&ws, &home, "blame", &["Source/a.cpp"]);
    // oracle-text: allowed blame's output is git's own layout, compared past the id width, which changes between git versions
    assert_eq!(blame_lines(&out.stdout), blame_lines(&want.stdout));
    assert_eq!(text(&out.stdout).lines().count(), 5);
    let again = pyn_out(&env, &ws, &[], &["blame", "Source/a.cpp"]);
    assert_eq!(objects_asked(&env), 0, "the contents were kept");
    assert_eq!(text(&again.stdout), text(&out.stdout));
}

/// The first and the third version hold the same content, which blame asks for once.
#[test]
fn a_file_that_went_back_to_an_earlier_content_is_blamed_in_a_fresh_clone() {
    let env = start();
    env.seed("alice", "Content/m.umap", "a\nb\nc\n", None);
    env.seed("alice", "Content/m.umap", "a\nB\nc\n", Some(1));
    env.seed("alice", "Content/m.umap", "a\nb\nc\n", Some(2));
    env.seed("alice", "Content/m.umap", "a\nb\nc\nd\n", Some(3));
    let ws = clone(&env, &["--local-store"]);
    env.take_requests();
    let out = pyn_out(&env, &ws, &[], &["blame", "Content/m.umap"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(objects_asked(&env), 2);
    let shown = text(&out.stdout);
    let lines: Vec<(&str, &str)> = shown
        .lines()
        .map(|l| {
            let revision = l.split_whitespace().nth(1).unwrap();
            (revision, l.split_once(") ").unwrap().1)
        })
        .collect();
    assert_eq!(
        lines,
        [("r1", "a"), ("r3", "b"), ("r1", "c"), ("r4", "d")],
        "{shown}"
    );
}

#[test]
fn with_no_server_and_a_content_missing_nothing_is_printed() {
    let env = seeded();
    let ws = clone(&env, &["--local-store"]);
    let out = pyn_out(
        &env,
        &ws,
        &[("PYN_SERVER", "http://127.0.0.1:1")],
        &["blame", "Source/a.cpp"],
    );
    assert!(!out.status.success());
    assert!(out.stdout.is_empty(), "{}", text(&out.stdout));
    assert!(
        text(&out.stderr).contains("local store"),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn offline_blame_works_once_the_contents_are_held() {
    let env = seeded();
    let ws = clone(&env, &["--local-store"]);
    let online = pyn_out(&env, &ws, &[], &["blame", "Source/a.cpp"]);
    pyn_out(&env, &ws, &[], &["blame", "Content/m.umap"]);
    let dead = [("PYN_SERVER", "http://127.0.0.1:1")];
    let offline = pyn_out(&env, &ws, &dead, &["blame", "Source/a.cpp"]);
    assert!(offline.status.success(), "{}", text(&offline.stderr));
    assert_eq!(text(&offline.stdout), text(&online.stdout));
    let exclusive = pyn_out(&env, &ws, &dead, &["blame", "Content/m.umap"]);
    assert!(exclusive.status.success(), "{}", text(&exclusive.stderr));
}

#[test]
fn an_exclusive_file_shows_the_revision_after_the_commit_id() {
    let env = seeded();
    let ws = clone(&env, &["--local-store"]);
    let home = env.dir("home");
    let out = pyn_out(&env, &ws, &[], &["blame", "Content/m.umap"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let shown = text(&out.stdout);
    let revs: Vec<&str> = shown
        .lines()
        .map(|l| l.split_whitespace().nth(1).unwrap())
        .collect();
    assert_eq!(revs, ["r1", "r2", "r2", "r3"], "{shown}");
    let want = oracle_in(&ws, &home, "blame", &["Content/m.umap"]);
    let unrevised: String = shown
        .lines()
        .map(|got| {
            let (id, rest) = got.split_once(' ').unwrap();
            let rest = rest.split_once(' ').unwrap().1;
            format!("{id} {rest}\n")
        })
        .collect();
    assert_eq!(blame_lines(unrevised.as_bytes()), blame_lines(&want.stdout));
    for args in [
        &["blame", "-p", "Content/m.umap"][..],
        &["blame", "--line-porcelain", "Content/m.umap"],
        &["blame", "--incremental", "Content/m.umap"],
        &["annotate", "Content/m.umap"],
    ] {
        let out = pyn_out(&env, &ws, &[], args);
        let want = oracle_in(&ws, &home, args[0], &args[1..]);
        // oracle-text: allowed blame's output is git's own layout, compared past the id width, which changes between git versions
        assert_eq!(
            blame_lines(&out.stdout),
            blame_lines(&want.stdout),
            "{args:?}"
        );
    }
    let shared = pyn_out(&env, &ws, &[], &["blame", "Source/a.cpp"]);
    let want = oracle_in(&ws, &home, "blame", &["Source/a.cpp"]);
    // oracle-text: allowed blame's output is git's own layout, compared past the id width, which changes between git versions
    assert_eq!(blame_lines(&shared.stdout), blame_lines(&want.stdout));
}

#[test]
fn without_the_local_store_it_says_how_to_turn_it_on() {
    let env = seeded();
    let ws = clone(&env, &["--no-local-store"]);
    let out = pyn_out(&env, &ws, &[], &["blame", "Source/a.cpp"]);
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("local_store true"),
        "{}",
        text(&out.stderr)
    );
}

/// Each line's author, summary and text from porcelain output, where commit ids differ between a store and real git.
fn digest(out: &Output) -> Vec<String> {
    let mut who = String::new();
    let mut summary = String::new();
    let mut lines = Vec::new();
    for l in text(&out.stdout).lines() {
        if let Some(a) = l.strip_prefix("author ") {
            who = a.into();
        } else if let Some(s) = l.strip_prefix("summary ") {
            summary = s.into();
        } else if let Some(t) = l.strip_prefix('\t') {
            lines.push(format!("{who}|{summary}|{t}"));
        }
    }
    lines
}

/// A plain git repository in `dir` with the same identity as `Solo`.
struct Plain {
    dir: PathBuf,
}

impl Plain {
    fn new(root: &Path) -> Self {
        let dir = root.join("plain");
        fs::create_dir_all(&dir).unwrap();
        let p = Plain { dir };
        p.run(&["init", "-q", "-b", "main"]);
        p
    }

    fn run(&self, args: &[&str]) -> Output {
        let out = git(&self.dir)
            .env("TZ", "UTC")
            .env("GIT_AUTHOR_NAME", "Sol Reyes")
            .env("GIT_AUTHOR_EMAIL", "sol@example.com")
            .env("GIT_COMMITTER_NAME", "Sol Reyes")
            .env("GIT_COMMITTER_EMAIL", "sol@example.com")
            .args(args)
            .output()
            .unwrap();
        if !["merge"].contains(&args[0]) {
            assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        }
        out
    }

    fn write(&self, path: &str, body: &str) {
        let file = self.dir.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, body).unwrap();
    }

    fn commit(&self, message: &str) {
        self.run(&["add", "-A"]);
        self.run(&["commit", "-q", "-m", message]);
    }
}

#[test]
fn a_staged_rename_keeps_its_history() {
    let s = Solo::new();
    let g = Plain::new(&s.root);
    let first = lines(&body(6));
    s.write("f.txt", &first);
    s.commit("one");
    g.write("f.txt", &first);
    g.commit("one");
    let more = format!("{first}added\n");
    s.ok(&["mv", "f.txt", "g.txt"]);
    s.write("g.txt", &more);
    s.ok(&["add", "-A"]);
    g.run(&["mv", "f.txt", "g.txt"]);
    g.write("g.txt", &more);
    g.run(&["add", "-A"]);
    let want = digest(&g.run(&["blame", "--line-porcelain", "g.txt"]));
    let got = digest(&s.pyn(&["blame", "--line-porcelain", "g.txt"]));
    assert_eq!(got, want);
    assert_eq!(got.iter().filter(|l| l.contains("|one|")).count(), 6);
    let want = digest(&g.run(&["blame", "--line-porcelain", "-C", "g.txt"]));
    assert_eq!(
        digest(&s.pyn(&["blame", "--line-porcelain", "-C", "g.txt"])),
        want
    );
}

#[test]
fn a_staged_copy_source_is_read_from_the_staged_content() {
    let s = Solo::new();
    let g = Plain::new(&s.root);
    let base = lines(&body(12));
    s.write("a.txt", &base);
    g.write("a.txt", &base);
    s.commit("one");
    g.commit("one");
    let edited = base.replace("line 6", "line six");
    s.write("a.txt", &edited);
    g.write("a.txt", &edited);
    s.ok(&["add", "a.txt"]);
    g.run(&["add", "a.txt"]);
    s.write("b.txt", &edited);
    g.write("b.txt", &edited);
    s.ok(&["add", "b.txt"]);
    g.run(&["add", "b.txt"]);
    let args = ["blame", "--line-porcelain", "-C", "-C", "b.txt"];
    assert_eq!(digest(&s.pyn(&args)), digest(&g.run(&args)));
}

#[test]
fn lines_of_the_side_being_merged_belong_to_its_commit() {
    let s = Solo::new();
    let g = Plain::new(&s.root);
    let base = lines(&body(8));
    s.write("f.txt", &base);
    g.write("f.txt", &base);
    s.commit("base");
    g.commit("base");
    let side = base.replace("line 4", "side four");
    let main = base.replace("line 4", "main four");
    s.ok(&["switch", "-c", "side"]);
    g.run(&["switch", "-q", "-c", "side"]);
    s.write("f.txt", &side);
    g.write("f.txt", &side);
    s.commit("side");
    g.commit("side");
    s.ok(&["switch", "main"]);
    g.run(&["switch", "-q", "main"]);
    s.write("f.txt", &main);
    g.write("f.txt", &main);
    s.commit("main");
    g.commit("main");
    assert!(!s.pyn(&["merge", "side"]).status.success());
    g.run(&["merge", "side"]);
    s.write("f.txt", &side);
    g.write("f.txt", &side);
    let want = digest(&g.run(&["blame", "--line-porcelain", "f.txt"]));
    let got = digest(&s.pyn(&["blame", "--line-porcelain", "f.txt"]));
    assert_eq!(got, want);
    assert!(got.iter().any(|l| l.contains("|side|side four")), "{got:?}");
}

#[test]
fn a_missing_commit_or_tree_says_the_store_is_damaged() {
    let s = Solo::new();
    s.write("f.txt", "a\nb\n");
    s.commit("one");
    s.write("f.txt", "a\nb\nc\n");
    s.commit("two");
    let tree = text(&s.oracle("rev-parse", &["HEAD~1^{tree}"]).stdout);
    let tree = tree.trim();
    let loose =
        s.w.join(".pyn/local_only/store/objects")
            .join(&tree[..2])
            .join(&tree[2..]);
    assert!(loose.is_file(), "{}", loose.display());
    fs::remove_file(loose).unwrap();
    let out = s.pyn(&["blame", "f.txt"]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(
        text(&out.stderr).contains("damaged"),
        "{}",
        text(&out.stderr)
    );
}

fn versions(env: &Env, count: usize) {
    for n in 1..=count {
        let mut body: Vec<String> = vec![if n >= 36 { "head two" } else { "head" }.into()];
        body.extend((1..=n).map(|i| format!("line {i}")));
        let base = (n > 1).then(|| n as u64 - 1);
        env.seed("alice", "Source/a.cpp", &lines(&body), base);
    }
}

fn history_asked(env: &Env) -> usize {
    env.take_requests()
        .iter()
        .filter(|r| r.contains("/history"))
        .count()
}

#[test]
fn only_the_versions_blame_reads_are_fetched() {
    let env = start();
    versions(&env, 40);
    let ws = clone(&env, &["--local-store"]);
    env.take_requests();
    let top = pyn_out(&env, &ws, &[], &["blame", "-L", "1,1", "Source/a.cpp"]);
    assert!(top.status.success(), "{}", text(&top.stderr));
    let asked = objects_asked(&env);
    assert!(
        (1..=14).contains(&asked),
        "{asked} object requests for one line near the top"
    );
    let full = pyn_out(&env, &ws, &[], &["blame", "Source/a.cpp"]);
    assert!(full.status.success(), "{}", text(&full.stderr));
    let more = objects_asked(&env);
    assert_eq!(asked + more, 39, "every older version once, none twice");
    let want = oracle_in(&ws, &env.dir("home"), "blame", &["Source/a.cpp"]);
    // oracle-text: allowed blame's output is git's own layout, compared past the id width, which changes between git versions
    assert_eq!(blame_lines(&full.stdout), blame_lines(&want.stdout));
}

#[test]
fn only_an_exclusive_path_asks_for_revision_numbers() {
    let env = seeded();
    let ws = clone(&env, &["--local-store"]);
    env.take_requests();
    pyn_out(&env, &ws, &[], &["blame", "Source/a.cpp"]);
    assert_eq!(
        history_asked(&env),
        0,
        "a shared path needs no revision numbers"
    );
    pyn_out(&env, &ws, &[], &["blame", "Content/m.umap"]);
    assert!(history_asked(&env) > 0);
}
