//! What the workspace records in `.pyn/local_only/`: written whole, changed by one command at a time, and rebuilt or
//! named when it is damaged.

use crate::common;
use crate::common::start_without_shared_numbers;

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use common::{REPO, start};
use tempfile::{TempDir, tempdir};

struct Solo {
    _tmp: TempDir,
    home: PathBuf,
    w: PathBuf,
}

impl Solo {
    /// A repository with no server and an identity.
    fn new() -> Self {
        let tmp = tempdir().unwrap();
        let root = pyn_git::canonicalize(tmp.path()).unwrap();
        let (home, w) = (root.join("home"), root.join("w"));
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&w).unwrap();
        let s = Solo { _tmp: tmp, home, w };
        s.ok(&["init"]);
        s.ok(&["config", "user.name", "Sol Reyes"]);
        s.ok(&["config", "user.email", "sol@example.com"]);
        s
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_pyn"));
        cmd.args(args)
            .current_dir(&self.w)
            .env_clear()
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("PYN_CONFIG_DIR", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for name in ["PATH", "SYSTEMROOT"] {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    }

    fn fails(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(!out.status.success(), "{args:?}: {}", text(&out.stdout));
        text(&out.stderr)
    }

    fn write(&self, path: &str, content: &str) {
        let file = self.w.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, content).unwrap();
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.w.join(path)).unwrap()
    }

    fn commit(&self, path: &str, content: &str) {
        self.write(path, content);
        self.ok(&["add", path]);
        self.ok(&["commit", "-m", path]);
    }

    fn state(&self, name: &str) -> PathBuf {
        self.w.join(".pyn/local_only/state").join(name)
    }

    fn short_status(&self) -> String {
        self.ok(&["status", "--short"])
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Takes the lock of a workspace as a running command has it.
fn hold(state: &Path) -> File {
    let lock = File::create(state.join("workspace.lock")).unwrap();
    lock.lock().unwrap();
    lock
}

#[test]
fn adds_at_the_same_time_stage_what_they_say_they_staged() {
    let s = Solo::new();
    let names: Vec<String> = (0..12).map(|n| format!("f{n}.txt")).collect();
    for name in &names {
        s.write(name, name);
    }
    let running: Vec<_> = names
        .iter()
        .map(|name| s.command(&["add", name]).spawn().unwrap())
        .collect();
    let mut staged = Vec::new();
    for (name, child) in names.iter().zip(running) {
        let out = child.wait_with_output().unwrap();
        match out.status.success() {
            true => staged.push(format!("A  {name}")),
            false => assert!(text(&out.stderr).contains("changing this workspace")),
        }
    }
    staged.sort();
    let status = s.short_status();
    let mut listed: Vec<&str> = status.lines().filter(|l| l.starts_with("A ")).collect();
    listed.sort_unstable();
    assert_eq!(listed, staged);
    assert!(!staged.is_empty());
}

#[test]
fn a_command_that_changes_the_workspace_is_refused_while_another_runs_and_reading_goes_on() {
    let s = Solo::new();
    s.commit("a.txt", "one\n");
    s.write("a.txt", "two\n");
    let lock = hold(&s.state(""));
    fs::write(s.state("workspace.lock.holder"), "4711\npull\n").unwrap();
    for args in [
        &["add", "a.txt"][..],
        &["commit", "-am", "two"],
        &["checkout", "--", "a.txt"],
        &["reset", "--hard", "--yes"],
        &["stash"],
        &["switch", "-c", "topic"],
        &["branch", "topic"],
        &["config", "set", "editor", "vi"],
    ] {
        let said = s.fails(args);
        assert!(
            said.contains("`pyn pull` (process 4711)"),
            "{args:?}: {said}"
        );
    }
    assert_eq!(s.read("a.txt"), "two\n");
    assert_eq!(s.short_status(), " M a.txt\n?? .pyn/pyn.toml\n");
    assert!(s.ok(&["diff"]).contains("+two"));
    assert!(s.ok(&["log"]).contains("a.txt"));
    assert_eq!(s.ok(&["branch"]), "* main\n");
    assert_eq!(s.ok(&["stash", "list"]), "");
    // The system lets go of the lock of a command that was killed, and nothing has to be cleared.
    drop(lock);
    s.ok(&["commit", "-am", "two"]);
    assert!(!s.state("workspace.lock.holder").exists());
}

#[cfg(unix)]
#[test]
fn the_commands_an_exec_line_runs_can_change_the_workspace() {
    let s = Solo::new();
    s.commit("a.txt", "one\n");
    s.commit("b.txt", "one\n");
    let pyn = env!("CARGO_BIN_EXE_pyn");
    let line = format!("echo c > c.txt && {pyn} add c.txt && {pyn} commit -m made");
    s.ok(&["rebase", "--exec", &line, "HEAD~1"]);
    assert!(s.ok(&["log"]).contains("made"));
    assert_eq!(s.short_status(), "?? .pyn/pyn.toml\n");
}

#[test]
fn a_damaged_record_of_the_files_is_rebuilt_from_the_last_commit() {
    let s = Solo::new();
    s.commit("a.txt", "one\n");
    s.commit("d/b.txt", "one\n");
    s.write("a.txt", "two\n");
    s.write("new.txt", "new\n");
    let expected = s.short_status();
    let file = s.state("files.toml");
    let whole = fs::read_to_string(&file).unwrap();
    let cut = whole.len() - 40;
    for damage in [
        Some(""),
        Some(&whole[..cut]),
        Some("version = 2\n[fi"),
        None,
    ] {
        match damage {
            Some(text) => fs::write(&file, text).unwrap(),
            None => fs::remove_file(&file).unwrap(),
        }
        let out = s.run(&["status", "--short"]);
        assert_eq!(
            text(&out.stdout),
            expected,
            "{damage:?}: {}",
            text(&out.stderr)
        );
        assert!(text(&out.stderr).contains("files.toml"));
        assert_eq!(fs::read_to_string(&file).unwrap(), whole);
        assert_eq!(text(&s.run(&["status"]).stderr), "");
    }
    fs::write(&file, "").unwrap();
    s.ok(&["commit", "-am", "two"]);
    assert_eq!(s.short_status(), "?? .pyn/pyn.toml\n?? new.txt\n");
}

#[test]
fn a_record_damaged_during_a_merge_is_rebuilt_with_the_merge_still_to_finish() {
    let s = Solo::new();
    s.commit("a.txt", "one\n");
    s.ok(&["switch", "-c", "topic"]);
    s.commit("a.txt", "theirs\n");
    s.commit("theirs.txt", "theirs\n");
    s.ok(&["switch", "main"]);
    s.commit("a.txt", "ours\n");
    s.fails(&["merge", "topic"]);
    let expected = s.short_status();
    let file = s.state("files.toml");
    let whole = fs::read_to_string(&file).unwrap();
    fs::write(&file, "").unwrap();
    assert_eq!(s.short_status(), expected);
    assert_eq!(fs::read_to_string(&file).unwrap(), whole);
    s.ok(&["merge", "--abort"]);
    assert_eq!(s.read("a.txt"), "ours\n");
    assert!(!s.w.join("theirs.txt").exists());
}

#[test]
fn other_damaged_state_is_named_with_what_to_do() {
    let s = Solo::new();
    s.commit("a.txt", "one\n");
    for (file, damage, advice) in [
        ("state/index.toml", "", "pyn add"),
        ("state/index.toml", "version = 1\n[entr", "pyn add"),
        ("state/merge.toml", "", "pyn reset --hard"),
        ("state/needs_resolve.toml", "[files", "pyn lock"),
        ("config.toml", "local_store = \"tr", "delete it"),
    ] {
        let path = s.w.join(".pyn/local_only").join(file);
        let before = fs::read(&path).ok();
        fs::write(&path, damage).unwrap();
        let said = s.fails(&["status"]);
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(said.contains(name) && said.contains(advice), "{said}");
        assert_eq!(fs::read_to_string(&path).unwrap(), damage);
        // Doing what it says helps.
        fs::remove_file(&path).unwrap();
        assert_eq!(s.short_status(), "?? .pyn/pyn.toml\n");
        if let Some(before) = before {
            fs::write(&path, before).unwrap();
        }
    }
}

#[test]
fn a_workspace_whose_branch_was_cut_short_stays_on_it() {
    let s = Solo::new();
    s.commit("a.txt", "one\n");
    s.ok(&["switch", "-c", "topic"]);
    fs::write(s.state("branch"), "").unwrap();
    assert_eq!(s.ok(&["branch", "--show-current"]), "topic\n");
    s.commit("a.txt", "two\n");
    assert_eq!(fs::read_to_string(s.state("branch")).unwrap(), "");
    s.ok(&["switch", "main"]);
    assert_eq!(s.read("a.txt"), "one\n");
}

#[test]
fn a_clone_rebuilds_its_record_with_the_revisions_of_the_server() {
    let env = start();
    env.seed("alice", "a.txt", "one\n", None);
    env.seed("alice", "a.txt", "two\n", Some(1));
    env.seed("alice", "b.umap", "map", None);
    let ws = env.dir("ws");
    let source = env.source(REPO);
    env.ok(
        &env.dir("home"),
        "alice",
        &["clone", &source, ws.to_str().unwrap()],
    );
    let file = ws.join(".pyn/local_only/state/files.toml");
    let whole = fs::read_to_string(&file).unwrap();
    fs::write(&file, "").unwrap();
    let status = env.ok(&ws, "alice", &["status"]);
    assert!(status.contains("everything is up to date"), "{status}");
    assert_eq!(fs::read_to_string(&file).unwrap(), whole);

    let config = ws.join(".pyn/local_only/config.toml");
    fs::write(&config, "").unwrap();
    let said = env.fails(&ws, "alice", &["status"]);
    assert!(
        said.contains("config.toml") && said.contains("repo = "),
        "{said}"
    );
}

#[test]
fn a_push_keeps_what_was_committed_while_it_waited() {
    let env = start_without_shared_numbers();
    env.seed("alice", "a.txt", "one\n", None);
    let ws = env.dir("ws");
    let source = env.source(REPO);
    env.ok(
        &env.dir("home"),
        "alice",
        &["clone", &source, ws.to_str().unwrap()],
    );
    fs::write(ws.join("a.txt"), "two\n").unwrap();
    env.ok(&ws, "alice", &["commit", "-am", "two"]);
    let state = ws.join(".pyn/local_only/state");
    let lock = hold(&state);
    let published = ws.join(".pyn/local_only/store/refs/remotes/origin/main");
    let before = fs::read(&published).unwrap();
    let push = env.spawn(&ws, "alice", &["push"]);
    while fs::read(&published).is_ok_and(|now| now == before) {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    // The commit is made in a copy, as the lock is held here to keep the push waiting.
    let other = env.dir("other");
    copy_changed(&ws, &other);
    fs::write(other.join("a.txt"), "three\n").unwrap();
    env.ok(&other, "alice", &["commit", "-am", "three"]);
    copy_changed(&other, &ws);
    drop(lock);
    let out = push.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let status = env.ok(&ws, "alice", &["--json", "status"]);
    let status: serde_json::Value = serde_json::from_str(&status).unwrap();
    let file = &status["files"][0];
    assert_eq!(file["path"], "a.txt");
    assert_eq!(file["revision"], serde_json::Value::Null);
    assert_eq!(file["states"], serde_json::json!(["local_commit"]));
    assert_eq!(status["unpublished_commits"], 1);
}

/// Copies the files of `from` that `to` lacks or has with other content, but not the lock.
fn copy_changed(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap().flatten() {
        let (source, target) = (entry.path(), to.join(entry.file_name()));
        if entry.file_type().unwrap().is_dir() {
            copy_changed(&source, &target);
        } else if !entry
            .file_name()
            .to_string_lossy()
            .contains("workspace.lock")
        {
            let content = fs::read(&source).unwrap();
            if fs::read(&target).ok().as_ref() != Some(&content) {
                let _ = fs::remove_file(&target);
                fs::write(&target, content).unwrap();
            }
        }
    }
}

#[test]
fn a_refused_rebase_of_a_branch_only_the_server_has_switches_to_nothing() {
    let env = start();
    env.seed("alice", "a.txt", "one\n", None);
    let ws = env.dir("ws");
    let source = env.source(REPO);
    env.ok(
        &env.dir("home"),
        "alice",
        &["clone", &source, ws.to_str().unwrap()],
    );
    env.ok(&env.dir("seed"), "alice", &["branch", "feat"]);
    fs::write(ws.join("a.txt"), "edited\n").unwrap();
    env.fails(&ws, "alice", &["rebase", "--autostash", "nosuch", "feat"]);
    assert_eq!(env.ok(&ws, "alice", &["branch"]), "* main\n");
    assert_eq!(fs::read_to_string(ws.join("a.txt")).unwrap(), "edited\n");
    env.ok(&ws, "alice", &["rebase", "--autostash", "main", "feat"]);
    assert_eq!(env.ok(&ws, "alice", &["branch"]), "* feat\n  main\n");
    assert_eq!(fs::read_to_string(ws.join("a.txt")).unwrap(), "edited\n");
    env.fails(&ws, "alice", &["rebase", "--autostash", "nosuch", "-"]);
    assert_eq!(
        env.ok(&ws, "alice", &["branch", "--show-current"]),
        "feat\n"
    );
}

#[test]
fn a_renamed_branch_is_not_the_previous_one() {
    let s = Solo::new();
    s.commit("a.txt", "one\n");
    s.ok(&["switch", "-c", "topic"]);
    s.ok(&["branch", "-m", "renamed"]);
    s.ok(&["switch", "-"]);
    assert_eq!(s.ok(&["branch", "--show-current"]), "main\n");
    s.ok(&["switch", "-"]);
    assert_eq!(s.ok(&["branch", "--show-current"]), "renamed\n");
}

#[test]
fn a_ref_lock_of_a_killed_command_does_not_block_the_way_out_of_an_autostash() {
    for way in ["--abort", "--quit"] {
        let s = Solo::new();
        s.commit("a.txt", "one\n");
        s.write("a.txt", "edited\n");
        s.ok(&["stash"]);
        let store = s.w.join(".pyn/local_only/store");
        let id = fs::read_to_string(store.join("refs/stash")).unwrap();
        s.ok(&["stash", "drop"]);
        // Stopped with the changes aside, while it wrote refs.
        fs::write(s.state("autostash"), id).unwrap();
        let ago = |secs| std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
        let holder = File::create(s.state("workspace.lock.holder")).unwrap();
        holder.set_modified(ago(60)).unwrap();
        drop(holder);
        let before = ago(5);
        for name in ["refs/stash.lock", "refs/heads/main.lock", "HEAD.lock"] {
            File::create(store.join(name))
                .unwrap()
                .set_modified(before)
                .unwrap();
        }
        s.ok(&["rebase", way]);
        assert!(!s.state("autostash").exists());
        if way == "--quit" {
            assert_eq!(s.read("a.txt"), "one\n");
            s.ok(&["stash", "pop"]);
        }
        assert_eq!(s.read("a.txt"), "edited\n");
        s.ok(&["commit", "-am", "two"]);
    }
}

#[test]
fn a_head_lock_of_a_killed_switch_is_cleared_and_the_switch_logged_by_the_next_change() {
    let s = Solo::new();
    s.commit("a.txt", "one\n");
    s.ok(&["branch", "topic"]);
    let store = s.w.join(".pyn/local_only/store");
    let lock = store.join("HEAD.lock");
    fs::write(&lock, "").unwrap();
    s.ok(&["switch", "topic"]);
    // The command that held the lock was killed: its holder file is older than the lock.
    let ago = |secs| std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
    let holder = File::create(s.state("workspace.lock.holder")).unwrap();
    holder.set_modified(ago(60)).unwrap();
    drop(holder);
    File::options()
        .write(true)
        .open(&lock)
        .unwrap()
        .set_modified(ago(5))
        .unwrap();
    s.write("b.txt", "two\n");
    s.ok(&["add", "b.txt"]);
    s.ok(&["commit", "-m", "two"]);
    assert!(!lock.exists());
    let log = s.ok(&["reflog"]);
    let whys: Vec<&str> = log
        .lines()
        .filter_map(|l| l.split_once("}: "))
        .map(|(_, w)| w)
        .collect();
    assert_eq!(
        whys[..2],
        ["commit: two", "checkout: moving from main to topic"],
        "{log}"
    );
}

#[test]
fn settings_that_do_not_parse_are_named_and_left_as_they_are() {
    let s = Solo::new();
    let user = s.home.join("config.toml");
    let typo = "server = \"https://pyn.example.com\nrepo = \"team/game\"\n";
    fs::write(&user, typo).unwrap();
    for args in [
        &["config", "set", "--global", "editor", "vi"][..],
        &["config", "unset", "--global", "repo"],
        &["config", "list"],
        &["status"],
    ] {
        let said = s.fails(args);
        assert!(said.contains(user.to_str().unwrap()), "{args:?}: {said}");
        assert_eq!(fs::read_to_string(&user).unwrap(), typo);
    }
    s.ok(&["version"]);
    fs::write(&user, "repo = \"team/game\"\n").unwrap();
    s.ok(&["config", "set", "--global", "editor", "vi"]);
    let kept = fs::read_to_string(&user).unwrap();
    assert!(kept.contains("team/game") && kept.contains("vi"), "{kept}");
}

/// In a git repository too, where pyn keeps settings of its own.
#[test]
fn settings_of_a_git_repository_that_do_not_parse_are_left_as_they_are() {
    let s = Solo::new();
    let repo = s.home.join("g");
    fs::create_dir(&repo).unwrap();
    let run = |args: &[&str]| s.command(args).current_dir(&repo).output().unwrap();
    assert!(run(&["init-git"]).status.success());
    assert!(run(&["config", "set", "editor", "vi"]).status.success());
    let file = repo.join(".pyn/local_only/config.toml");
    let typo = "editor = \"vi\nemail = \"a@example.com\"\n";
    fs::write(&file, typo).unwrap();
    let out = run(&["config", "set", "email", "b@example.com"]);
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("config.toml"));
    assert_eq!(fs::read_to_string(&file).unwrap(), typo);
}

/// The files.toml of a repository whose branches `main` and `topic` differ, damaged, with `main` checked out.
fn two_branches() -> Solo {
    let s = Solo::new();
    s.commit("a.txt", "main\n");
    s.commit("b.txt", "main\n");
    s.ok(&["switch", "-c", "topic"]);
    s.commit("a.txt", "topic\n");
    s.commit("c.txt", "topic\n");
    s.ok(&["switch", "main"]);
    s
}

#[test]
fn reading_a_damaged_workspace_that_another_command_has_writes_nothing() {
    let s = two_branches();
    let expected = s.short_status();
    fs::write(s.state("files.toml"), "").unwrap();
    let lock = hold(&s.state(""));
    let out = s.run(&["status", "--short"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), expected);
    assert_eq!(fs::read_to_string(s.state("files.toml")).unwrap(), "");
    s.fails(&["add", "a.txt"]);
    drop(lock);
    assert_eq!(s.short_status(), expected);
    assert_ne!(fs::read_to_string(s.state("files.toml")).unwrap(), "");
}

#[test]
fn a_rebuild_waits_for_a_switch_and_goes_by_the_branch_it_went_to() {
    let s = two_branches();
    let main = fs::read_to_string(s.state("files.toml")).unwrap();
    s.ok(&["switch", "topic"]);
    let topic = fs::read_to_string(s.state("files.toml")).unwrap();
    s.ok(&["switch", "main"]);
    assert_ne!(main, topic);
    for _ in 0..4 {
        // The switch is between its files and its record, as the lock is held here in its place.
        fs::write(s.state("files.toml"), "").unwrap();
        let lock = hold(&s.state(""));
        let status = s.command(&["status", "--short"]).spawn().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        s.write("a.txt", "topic\n");
        s.write("c.txt", "topic\n");
        fs::write(s.state("branch"), "topic\n").unwrap();
        fs::write(s.state("files.toml"), &topic).unwrap();
        drop(lock);
        let out = status.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert_eq!(fs::read_to_string(s.state("files.toml")).unwrap(), topic);
        assert_eq!(s.short_status(), "?? .pyn/pyn.toml\n");
        s.ok(&["switch", "main"]);
    }
}

#[test]
fn tags_and_a_conversion_wait_for_the_command_that_has_the_workspace() {
    let env = start();
    env.seed("alice", "a.txt", "one\n", None);
    let ws = clone(&env, &[]);
    let lock = hold(&ws.join(".pyn/local_only/state"));
    for args in [&["convert", "--home", "git", "--yes"][..], &["tag", "v1"]] {
        let said = env.fails(&ws, "alice", args);
        assert!(said.contains("changing this workspace"), "{args:?}: {said}");
    }
    env.ok(&ws, "alice", &["tag"]);
    assert!(ws.join(".pyn/local_only/store/HEAD").exists());
    drop(lock);
    env.ok(&ws, "alice", &["tag", "v1"]);
}

/// A clone of `alice/game` in `ws`.
fn clone(env: &common::Env, options: &[&str]) -> PathBuf {
    let ws = env.dir("ws");
    let source = env.source(REPO);
    let mut args = vec!["clone"];
    args.extend(options);
    args.extend([source.as_str(), ws.to_str().unwrap()]);
    env.ok(&env.dir("home"), "alice", &args);
    ws
}

#[test]
fn a_conversion_keeps_other_commands_out_and_deletes_nothing_that_changed_meanwhile() {
    let env = start();
    env.seed("alice", "a.txt", "one\n", None);
    let ws = clone(&env, &[]);
    fs::write(ws.join("a.txt"), "two\n").unwrap();
    env.ok(&ws, "alice", &["commit", "-am", "two"]);
    let heads = ws.join(".pyn/local_only/store/refs/heads");
    let tip = fs::read(heads.join("main")).unwrap();

    env.front.hold("/fetch");
    let convert = env.spawn(&ws, "alice", &["convert", "--home", "git", "--yes"]);
    env.front.wait_held();
    fs::write(ws.join("a.txt"), "three\n").unwrap();
    for args in [&["commit", "-am", "three"][..], &["push"], &["fetch"]] {
        let said = env.fails(&ws, "alice", args);
        assert!(said.contains("changing this workspace"), "{args:?}: {said}");
    }
    // What a pyn that does not know the lock would do.
    fs::write(heads.join("late"), &tip).unwrap();
    env.front.let_go();
    let out = convert.wait_with_output().unwrap();
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("changed while the conversion ran"));
    assert!(!ws.join(".git").exists());
    let branches = env.ok(&ws, "alice", &["branch"]);
    assert_eq!(branches, "  late\n* main\n");

    env.ok(&ws, "alice", &["convert", "--home", "git", "--yes"]);
    assert!(ws.join(".git/refs/heads/late").exists());
    assert!(!ws.join(".pyn/local_only/store").exists());
}

/// Two revisions of `Content/m.umap` and a clone at the first; what the server asks for is downloaded by `pyn lock`.
fn behind() -> (common::Env, PathBuf) {
    let env = start();
    env.seed("alice", "Content/m.umap", "one", None);
    let ws = clone(&env, &[]);
    env.seed("alice", "Content/m.umap", "two", Some(1));
    (env, ws)
}

fn states(env: &common::Env, ws: &Path, path: &str) -> Vec<String> {
    let out = env.ok(ws, "alice", &["--json", "status"]);
    let doc: serde_json::Value = serde_json::from_str(&out).unwrap();
    let files = doc["files"].as_array().unwrap().iter();
    files
        .filter(|f| f["path"] == path)
        .flat_map(|f| f["states"].as_array().unwrap().clone())
        .map(|s| s.as_str().unwrap().to_string())
        .collect()
}

#[test]
fn an_edit_saved_while_a_lock_waits_or_downloads_is_not_overwritten() {
    for waits in [true, false] {
        let (env, ws) = behind();
        let file = ws.join("Content/m.umap");
        let guard = waits.then(|| hold(&ws.join(".pyn/local_only/state")));
        if !waits {
            env.front.hold("/content");
        }
        let lock = env.spawn(&ws, "alice", &["lock", "Content/m.umap"]);
        match waits {
            true => while !env.ok(&ws, "alice", &["locks"]).contains("m.umap") {},
            false => env.front.wait_held(),
        }
        common::make_writable(&file);
        fs::write(&file, "mine").unwrap();
        drop(guard);
        env.front.let_go();
        let out = lock.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert_eq!(fs::read_to_string(&file).unwrap(), "mine", "waits: {waits}");
        let found = states(&env, &ws, "Content/m.umap");
        assert!(found.contains(&"needs_resolve".to_string()), "{found:?}");
        env.ok(&ws, "alice", &["lock", "--keep-mine", "Content/m.umap"]);
        env.ok(&ws, "alice", &["commit", "-am", "mine"]);
        env.ok(&ws, "alice", &["push"]);
    }
}

#[test]
fn a_rebuild_leaves_an_exclusive_edit_of_an_older_revision_to_be_resolved() {
    let (env, ws) = behind();
    let file = ws.join("Content/m.umap");
    common::make_writable(&file);
    fs::write(&file, "mine").unwrap();
    env.ok(&ws, "alice", &["update"]);
    assert!(states(&env, &ws, "Content/m.umap").contains(&"behind".to_string()));
    fs::write(ws.join(".pyn/local_only/state/files.toml"), "").unwrap();
    let found = states(&env, &ws, "Content/m.umap");
    for state in ["modified", "behind", "needs_resolve"] {
        assert!(found.contains(&state.to_string()), "{found:?}");
    }
    env.fails(&ws, "alice", &["commit", "-am", "mine"]);
    env.ok(&ws, "alice", &["lock", "--keep-mine", "Content/m.umap"]);
    env.ok(&ws, "alice", &["commit", "-am", "mine"]);
    env.ok(&ws, "alice", &["push"]);
}

#[test]
fn a_clone_of_an_older_commit_is_rebuilt_at_that_commit() {
    let env = start();
    env.seed("alice", "a.txt", "one\n", None);
    env.seed("alice", "gone.txt", "gone\n", None);
    env.seed("alice", "Content/m.umap", "one", None);
    let log = env.ok(&env.dir("home"), "alice", &["log", "--commits"]);
    let old = log.lines().nth(1).unwrap().split_whitespace().next();
    let old = old.unwrap().to_string();
    env.seed("alice", "a.txt", "two\n", Some(1));
    env.seed("alice", "Content/m.umap", "two", Some(1));
    env.seed("alice", "later.txt", "later\n", None);
    let ws = clone(&env, &["--revision", &old]);
    let file = ws.join(".pyn/local_only/state/files.toml");
    let whole = fs::read_to_string(&file).unwrap();
    assert!(!whole.contains("later.txt"));
    fs::write(&file, "").unwrap();
    env.ok(&ws, "alice", &["status"]);
    assert_eq!(fs::read_to_string(&file).unwrap(), whole);
    env.ok(&ws, "alice", &["update"]);
    assert_eq!(fs::read_to_string(ws.join("a.txt")).unwrap(), "two\n");
}

#[test]
fn settings_of_the_user_set_at_the_same_time_are_all_kept() {
    let s = Solo::new();
    let settings = [
        ("server", "https://pyn.example.com"),
        ("user", "sol"),
        ("repo", "team/game"),
        ("editor", "vi"),
        ("email", "sol@example.com"),
        ("upload_part_size", "32MiB"),
        ("allow_plaintext", "false"),
    ];
    for round in 0..5 {
        let _ = fs::remove_file(s.home.join("config.toml"));
        let running: Vec<_> = settings
            .iter()
            .map(|(key, value)| {
                s.command(&["config", "set", "--global", key, value])
                    .spawn()
            })
            .collect();
        for child in running {
            let out = child.unwrap().wait_with_output().unwrap();
            assert!(out.status.success(), "{}", text(&out.stderr));
        }
        let kept = fs::read_to_string(s.home.join("config.toml")).unwrap();
        for (key, _) in settings {
            assert!(
                kept.contains(&format!("{key} = ")),
                "{round}: {key}: {kept}"
            );
        }
    }
}

#[test]
fn a_command_that_ends_early_is_not_taken_for_a_killed_one() {
    let s = Solo::new();
    s.commit("a.txt", "one\n");
    let out = s.run(&["commit", "-m", "nothing"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(!s.state("workspace.lock.holder").exists());
}
