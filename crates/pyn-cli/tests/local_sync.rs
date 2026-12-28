//! `fetch`, `pull` and `push` against a real server with `local_store` on. Real git reads the store as an oracle for
//! semantics only.

use crate::common;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use common::{Env, REPO, start};
use pyn_testkit::tls::{Before, Speaks, TlsServer};

fn clone_with(env: &Env, name: &str, extra: &[&str]) -> PathBuf {
    let ws = env.dir(name);
    let source = env.source(REPO);
    let mut args = vec!["clone"];
    args.extend(extra);
    args.extend([source.as_str(), ws.to_str().unwrap()]);
    env.ok(&env.dir("home"), "alice", &args);
    pyn_git::canonicalize(&ws).unwrap()
}

fn store(ws: &Path) -> PathBuf {
    ws.join(".pyn/local_only/store")
}

fn git(ws: &Path, args: &[&str]) -> String {
    let out = Command::new(crate::gitsrv::program("git"))
        .arg("--git-dir")
        .arg(store(ws))
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn seeded() -> (Env, PathBuf) {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one\ntwo\nthree\n", None);
    env.seed("alice", "Source/b.cpp", "bee", None);
    env.seed("alice", "Content/m.umap", "map", None);
    let ws = clone_with(&env, "ws", &["--local-store"]);
    (env, ws)
}

fn commit_local(env: &Env, ws: &Path, user: &str, path: &str, text: &str, message: &str) {
    if let Some(dir) = Path::new(path).parent() {
        std::fs::create_dir_all(ws.join(dir)).unwrap();
    }
    let target = ws.join(path);
    if target.exists() {
        let mut perms = std::fs::metadata(&target).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        std::fs::set_permissions(&target, perms).unwrap();
    }
    std::fs::write(&target, text).unwrap();
    env.ok(ws, user, &["add", path]);
    env.ok(ws, user, &["commit", "-m", message]);
}

fn server_commits(env: &Env, ws: &Path) -> usize {
    let listed = env.ok(ws, "alice", &["log", "--commits"]).lines().count();
    let local = git(ws, &["rev-list", "--count", "origin/main..main"]);
    listed - local.trim().parse::<usize>().unwrap()
}

fn server_head(env: &Env, ws: &Path) -> String {
    let log = env.ok(ws, "alice", &["log", "--commits", "--limit", "1"]);
    log.lines()
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_string()
}

#[test]
fn a_shared_path_commit_is_pushed_with_the_id_it_has_locally() {
    let (env, ws) = seeded();
    let before = server_commits(&env, &ws);
    commit_local(
        &env,
        &ws,
        "alice",
        "Source/a.cpp",
        "one\nTWO\nthree\n",
        "edit",
    );
    commit_local(&env, &ws, "alice", "Source/new.cpp", "fresh", "add");
    let local = git(&ws, &["rev-parse", "main"]);
    let out = env.ok(&ws, "alice", &["push"]);
    assert!(out.contains("main -> main"), "{out}");

    assert_eq!(server_commits(&env, &ws), before + 2);
    assert_eq!(server_head(&env, &ws), &local[..10]);
    assert_eq!(git(&ws, &["rev-parse", "origin/main"]), local);
    let status = env.ok(&ws, "alice", &["status"]);
    assert!(!status.contains("local commit"), "{status}");
    assert_eq!(env.ok(&ws, "alice", &["push"]), "Everything up-to-date\n");

    let other = clone_with(&env, "other", &[]);
    assert_eq!(
        std::fs::read_to_string(other.join("Source/a.cpp")).unwrap(),
        "one\nTWO\nthree\n"
    );
    assert_eq!(
        std::fs::read_to_string(other.join("Source/new.cpp")).unwrap(),
        "fresh"
    );
    env.ok(&ws, "alice", &["update"]);
    assert!(
        env.ok(&ws, "alice", &["status"])
            .contains("everything is up to date")
    );
}

#[test]
fn an_exclusive_path_needs_a_live_lock_when_pushed() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    commit_local(&env, &ws, "alice", "Content/m.umap", "map2", "map");
    env.ok(&ws, "alice", &["unlock", "Content/m.umap"]);
    let err = env.fails(&ws, "alice", &["push"]);
    assert!(
        err.contains("lock required") && err.contains("pyn lock"),
        "{err}"
    );
    assert!(err.contains("nothing was pushed"), "{err}");
    assert_eq!(
        git(&ws, &["rev-parse", "origin/main"]),
        git(&ws, &["rev-parse", "main~1"]),
        "the refused push moved nothing"
    );

    let other = clone_with(&env, "other", &[]);
    env.ok(&other, "bob", &["lock", "Content/m.umap"]);
    let err = env.fails(&ws, "alice", &["push"]);
    assert!(err.contains("locked by someone else"), "{err}");
    env.ok(&other, "bob", &["unlock", "Content/m.umap"]);

    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(
        std::fs::read_to_string(clone_with(&env, "third", &[]).join("Content/m.umap")).unwrap(),
        "map2"
    );
    let status = env.ok(&ws, "alice", &["status"]);
    assert!(!status.contains("local commit"), "{status}");
}

/// Types the commands that the hint about a file someone else has locked names, in the folder `cwd`.
fn follow_the_way_out(env: &Env, cwd: &Path, text: &str) {
    let hint = (text.lines())
        .find(|line| line.contains("keep the edit"))
        .unwrap_or_else(|| panic!("no way out in {text}"));
    let commands: Vec<&str> = hint.split('`').skip(1).step_by(2).collect();
    let [first @ .., "pyn commit", "pyn status"] = &commands[..] else {
        panic!("{hint}");
    };
    for command in first {
        // The path is the last word, in quotes when a shell would read it as something else.
        let (words, path) = match command.split_once(" '") {
            Some((words, path)) => (words, path.strip_suffix('\'')),
            None => (*command, None),
        };
        let words: Vec<&str> = words.split(' ').skip(1).chain(path).collect();
        env.ok(cwd, "alice", &words);
    }
    env.ok(cwd, "alice", &["commit", "-m", "without the map"]);
    env.ok(cwd, "alice", &["push"]);
}

/// The subjects of the last commits of the current branch, the newest first.
fn subjects(env: &Env, ws: &Path, count: usize) -> Vec<String> {
    let log = env.ok(ws, "alice", &["log", "--json", "-n", &count.to_string()]);
    let log: serde_json::Value = serde_json::from_str(&log).unwrap();
    let entries = log["entries"].as_array().unwrap();
    let summary = |entry: &serde_json::Value| entry["summary"].as_str().unwrap().to_owned();
    entries.iter().map(summary).collect()
}

/// Commits an edit of `map`, which bob holds, with a file nobody does, from the folder `cwd`, and gives what that prints.
fn commit_with_held(env: &Env, (ws, cwd): (&Path, &Path), map: &str, flags: &[&str]) -> String {
    env.ok(ws, "alice", &["edit", "--yes", map]);
    std::fs::write(ws.join(map), "mine").unwrap();
    std::fs::write(ws.join("Source/with.cpp"), "with").unwrap();
    env.ok(ws, "alice", &["add", map, "Source/with.cpp"]);
    let out = env.run(cwd, "alice", &[&["commit"], flags].concat());
    let text = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{text}");
    text
}

#[test]
fn the_way_out_of_a_commit_of_a_file_locked_by_someone_else_keeps_the_edit() {
    const MAP: &str = "Content/m.umap";
    // The commits after the one with the map, whether a pull merges the server's in, whether the text is the commit's or
    // the push's, and what it goes back to.
    for (later, pull, at_commit, target) in [
        (0, false, true, "HEAD~1"),
        (0, false, false, "HEAD~1"),
        (2, false, false, "HEAD~3"),
        (1, true, false, "origin/main"),
    ] {
        let (env, ws) = seeded();
        let other = clone_with(&env, "other", &["--local-store"]);
        env.ok(&other, "bob", &["lock", MAP]);
        commit_local(&env, &ws, "alice", "Source/first.cpp", "first", "first");
        let mut text = commit_with_held(&env, (&ws, &ws), MAP, &["-m", "map"]);
        for n in 0..later {
            let path = format!("Source/later{n}.cpp");
            commit_local(&env, &ws, "alice", &path, "later", &path);
        }
        if pull {
            commit_local(&env, &other, "bob", "Source/b.cpp", "theirs", "b");
            env.ok(&other, "bob", &["push"]);
            env.ok(&ws, "alice", &["pull"]);
        }
        let refused = env.fails(&ws, "alice", &["push"]);
        assert!(refused.contains("locked by someone else"), "{refused}");
        if !at_commit {
            text = refused;
        }
        assert!(text.contains(&format!("--soft {target}`")), "{text}");
        follow_the_way_out(&env, &ws, &text);

        assert_eq!(read(&ws, MAP), "mine", "{target}: the edit is kept");
        let third = clone_with(&env, "third", &[]);
        assert_eq!(read(&third, MAP), "map", "{target}");
        assert_eq!(read(&third, "Source/with.cpp"), "with", "{target}");
        if !pull {
            assert_eq!(
                subjects(&env, &ws, 2),
                ["without the map", "first"],
                "{target}"
            );
        }

        env.ok(&other, "bob", &["unlock", MAP]);
        env.ok(&ws, "alice", &["lock", MAP]);
        env.ok(&ws, "alice", &["commit", "-am", "map"]);
        env.ok(&ws, "alice", &["push"]);
        let last = clone_with(&env, "last", &[]);
        assert_eq!(read(&last, MAP), "mine", "{target}");
    }
}

#[test]
fn the_way_out_names_the_path_as_a_shell_in_the_folder_takes_it() {
    for (map, folder, typed) in [
        ("Content/m.umap", "Source", "../Content/m.umap"),
        ("Content/a;b $(c).umap", "", "'Content/a;b $(c).umap'"),
    ] {
        for at_commit in [true, false] {
            let (env, ws) = seeded();
            if map != "Content/m.umap" {
                env.seed("alice", map, "map", None);
                env.ok(&ws, "alice", &["pull"]);
            }
            let other = clone_with(&env, "other", &["--local-store"]);
            env.ok(&other, "bob", &["lock", map]);
            let cwd = ws.join(folder);
            let mut text = commit_with_held(&env, (&ws, &cwd), map, &["-m", "map"]);
            if !at_commit {
                text = env.fails(&cwd, "alice", &["push"]);
            }
            assert!(
                text.contains(&format!("restore --staged {typed}`")),
                "{text}"
            );
            follow_the_way_out(&env, &cwd, &text);
            assert_eq!(read(&ws, map), "mine", "{map}");
            let third = clone_with(&env, "third", &[]);
            assert_eq!(read(&third, map), "map");
            assert_eq!(read(&third, "Source/with.cpp"), "with");
        }
    }
}

#[test]
fn the_way_out_of_a_push_of_another_branch_switches_to_it_first() {
    const MAP: &str = "Content/m.umap";
    let (env, ws) = seeded();
    let other = clone_with(&env, "other", &["--local-store"]);
    env.ok(&other, "bob", &["lock", MAP]);
    commit_local(&env, &ws, "alice", "Source/first.cpp", "first", "first");
    env.ok(&ws, "alice", &["switch", "-c", "feature"]);
    env.ok(&ws, "alice", &["push", "-u", "origin", "feature"]);
    commit_with_held(&env, (&ws, &ws), MAP, &["-m", "map"]);
    env.ok(&ws, "alice", &["switch", "main"]);
    let refused = env.fails(&ws, "alice", &["push", "origin", "feature"]);
    assert!(
        refused.contains("run `pyn switch feature`, then `pyn reset --soft HEAD~1`"),
        "{refused}"
    );
    follow_the_way_out(&env, &ws, &refused);
    assert_eq!(subjects(&env, &ws, 2), ["without the map", "first"]);
    assert_eq!(read(&ws, MAP), "mine");
    env.ok(&ws, "alice", &["checkout", "--yes", "--", MAP]);
    env.ok(&ws, "alice", &["switch", "main"]);
    assert_eq!(subjects(&env, &ws, 1), ["first"], "main stays");
}

#[test]
fn an_amended_merge_is_not_told_to_go_back_over_itself() {
    const MAP: &str = "Content/m.umap";
    let (env, ws) = seeded();
    let other = clone_with(&env, "other", &["--local-store"]);
    env.ok(&other, "bob", &["lock", MAP]);
    commit_local(&env, &ws, "alice", "Source/first.cpp", "first", "first");
    commit_local(&env, &other, "bob", "Source/b.cpp", "theirs", "b");
    env.ok(&other, "bob", &["push"]);
    env.ok(&ws, "alice", &["pull"]);
    let text = commit_with_held(&env, (&ws, &ws), MAP, &["--amend", "--no-edit"]);
    assert!(text.contains("is locked by bob"), "{text}");
    assert!(!text.contains("reset --soft"), "{text}");
}

#[test]
fn a_new_exclusive_path_in_a_local_commit_shows_exclusive_and_locks_with_no_base() {
    // A lock is optional for the new file; one that is taken is used up by the push.
    let (env, ws) = seeded();
    std::fs::create_dir_all(ws.join("Content")).unwrap();
    std::fs::write(ws.join("Content/fresh.uasset"), "x").unwrap();
    env.ok(&ws, "alice", &["add", "Content/fresh.uasset"]);
    env.ok(&ws, "alice", &["commit", "-m", "fresh"]);
    let status = env.ok(&ws, "alice", &["status"]);
    let row = status.lines().find(|l| l.contains("fresh.uasset")).unwrap();
    assert!(row.starts_with("exclusive"), "{status}");
    assert!(!status.contains("needs lock"), "{status}");

    let out = env.ok(&ws, "alice", &["lock", "Content/fresh.uasset"]);
    assert!(out.contains("locked Content/fresh.uasset"), "{out}");
    env.ok(&ws, "alice", &["push"]);
    assert!(env.ok(&ws, "alice", &["locks"]).contains("no locks"));
    assert_eq!(
        std::fs::read_to_string(clone_with(&env, "other", &[]).join("Content/fresh.uasset"))
            .unwrap(),
        "x"
    );
}

#[test]
fn a_stale_base_on_a_path_the_server_lacks_does_not_suggest_update() {
    let (env, ws) = seeded();
    let err = env.fails(
        &ws,
        "alice",
        &["lock", "Content/none.uasset", "--base", "3"],
    );
    assert!(err.contains("stale_base"), "{err}");
    assert!(!err.contains("pyn update"), "{err}");
}

#[test]
fn a_lapsed_lease_is_refused_like_no_lock() {
    use pyn_core::{MetadataStore, RepoId, RepoPath, UserId};
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    commit_local(&env, &ws, "alice", "Content/m.umap", "map2", "map");
    env.ok(&ws, "alice", &["unlock", "Content/m.umap"]);
    let now = chrono::Utc::now();
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(env.meta.acquire_lock(
            &RepoId::new("t"),
            &RepoPath::new("Content/m.umap").unwrap(),
            &UserId::new("alice"),
            now - chrono::Duration::hours(3),
            now - chrono::Duration::hours(1),
            10,
        ))
        .unwrap();
    let err = env.fails(&ws, "alice", &["push"]);
    assert!(err.contains("lock required"), "{err}");
}

#[test]
fn a_non_fast_forward_is_replayed_by_pull_rebase_and_pushed() {
    let (env, ws) = seeded();
    let other = clone_with(&env, "other", &["--local-store"]);
    commit_local(
        &env,
        &other,
        "alice",
        "Source/a.cpp",
        "ONE\ntwo\nthree\n",
        "first line",
    );
    env.ok(&other, "alice", &["push"]);

    commit_local(
        &env,
        &ws,
        "alice",
        "Source/a.cpp",
        "one\ntwo\nTHREE\n",
        "last line",
    );
    commit_local(&env, &ws, "alice", "Source/b.cpp", "bee2", "b");
    let err = env.fails(&ws, "alice", &["push"]);
    assert!(
        err.contains("non-fast-forward") && err.contains("pyn pull"),
        "{err}"
    );

    let out = env.ok(&ws, "alice", &["pull", "--rebase"]);
    assert!(out.contains("Rebased 2 local commit(s)"), "{out}");
    assert_eq!(
        std::fs::read_to_string(ws.join("Source/a.cpp")).unwrap(),
        "ONE\ntwo\nTHREE\n"
    );
    assert_eq!(
        git(&ws, &["rev-list", "--count", "origin/main..main"]),
        "2\n"
    );
    assert_eq!(
        git(&ws, &["cat-file", "blob", "main:Source/a.cpp"]),
        "ONE\ntwo\nTHREE\n"
    );
    git(&ws, &["fsck", "--strict"]);

    env.ok(&ws, "alice", &["push"]);
    assert_eq!(env.ok(&ws, "alice", &["verify"]), "");
    assert_eq!(
        git(&ws, &["rev-parse", "main"]),
        git(&ws, &["rev-parse", "origin/main"])
    );
    let third = clone_with(&env, "third", &[]);
    assert_eq!(
        std::fs::read_to_string(third.join("Source/a.cpp")).unwrap(),
        "ONE\ntwo\nTHREE\n"
    );
    assert_eq!(
        std::fs::read_to_string(third.join("Source/b.cpp")).unwrap(),
        "bee2"
    );
    let status = env.ok(&ws, "alice", &["status"]);
    assert!(!status.contains("local commit"), "{status}");
}

#[test]
fn fetch_stores_another_clients_commits_and_pull_fast_forwards() {
    let (env, ws) = seeded();
    let tip = git(&ws, &["rev-parse", "main"]);
    let other = clone_with(&env, "other", &["--local-store"]);
    commit_local(&env, &other, "alice", "Source/c.cpp", "sea", "c");
    env.ok(&other, "alice", &["push"]);
    let theirs = git(&other, &["rev-parse", "main"]);

    let out = env.ok(&ws, "alice", &["fetch"]);
    assert!(out.contains("origin/main"), "{out}");
    assert_eq!(git(&ws, &["rev-parse", "origin/main"]), theirs);
    assert_eq!(
        git(&ws, &["rev-parse", "main"]),
        tip,
        "fetch leaves the local branch"
    );
    assert!(!ws.join("Source/c.cpp").exists(), "fetch leaves the files");
    assert_eq!(git(&ws, &["cat-file", "-t", theirs.trim()]), "commit\n");
    assert_eq!(
        env.ok(&ws, "alice", &["fetch"]),
        "",
        "nothing new prints nothing"
    );

    let out = env.ok(&ws, "alice", &["pull"]);
    assert!(out.contains("Fast-forward"), "{out}");
    assert_eq!(git(&ws, &["rev-parse", "main"]), theirs);
    assert_eq!(
        std::fs::read_to_string(ws.join("Source/c.cpp")).unwrap(),
        "sea"
    );
    assert!(
        env.ok(&ws, "alice", &["pull"])
            .contains("Already up to date.")
    );
}

#[test]
fn a_pull_will_not_overwrite_an_uncommitted_change() {
    let (env, ws) = seeded();
    let other = clone_with(&env, "other", &["--local-store"]);
    commit_local(&env, &other, "alice", "Source/b.cpp", "theirs", "t");
    env.ok(&other, "alice", &["push"]);
    std::fs::write(ws.join("Source/b.cpp"), "dirty").unwrap();
    let err = env.fails(&ws, "alice", &["pull"]);
    assert!(
        err.contains("would be overwritten") && err.contains("Source/b.cpp"),
        "{err}"
    );
}

fn delete_local(env: &Env, ws: &Path, user: &str, path: &str, message: &str) {
    let target = ws.join(path);
    #[allow(clippy::permissions_set_readonly_false)]
    {
        let mut perms = std::fs::metadata(&target).unwrap().permissions();
        perms.set_readonly(false);
        std::fs::set_permissions(&target, perms).unwrap();
    }
    std::fs::remove_file(&target).unwrap();
    env.ok(ws, user, &["add", path]);
    env.ok(ws, user, &["commit", "-m", message]);
}

#[test]
fn a_local_deletion_of_a_shared_path_is_pushed() {
    let (env, ws) = seeded();
    let before = server_commits(&env, &ws);
    delete_local(&env, &ws, "alice", "Source/b.cpp", "drop");
    let local = git(&ws, &["rev-parse", "main"]);
    env.ok(&ws, "alice", &["push"]);

    assert_eq!(server_commits(&env, &ws), before + 1);
    assert_eq!(server_head(&env, &ws), &local[..10]);
    let status = env.ok(&ws, "alice", &["status"]);
    assert!(!status.contains("local commit"), "{status}");
    assert!(!ws.join("Source/b.cpp").exists());
    let other = clone_with(&env, "other", &[]);
    assert!(!other.join("Source/b.cpp").exists());
    assert!(other.join("Source/a.cpp").exists());
    assert_eq!(env.ok(&ws, "alice", &["push"]), "Everything up-to-date\n");
}

#[test]
fn a_local_deletion_of_an_exclusive_path_needs_a_live_lock() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    delete_local(&env, &ws, "alice", "Content/m.umap", "drop the map");
    env.ok(&ws, "alice", &["unlock", "Content/m.umap"]);
    let before = server_commits(&env, &ws);

    let err = env.fails(&ws, "alice", &["push"]);
    assert!(err.contains("lock required"), "{err}");
    assert!(err.contains("nothing was pushed"), "{err}");
    assert_eq!(server_commits(&env, &ws), before);

    let other = clone_with(&env, "other", &[]);
    env.ok(&other, "bob", &["lock", "Content/m.umap"]);
    let err = env.fails(&ws, "alice", &["push"]);
    assert!(err.contains("locked by someone else"), "{err}");
    env.ok(&other, "bob", &["unlock", "Content/m.umap"]);

    env.ok(&ws, "alice", &["lock", "Content/m.umap", "--base", "1"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(server_commits(&env, &ws), before + 1);
    assert!(
        !clone_with(&env, "third", &[])
            .join("Content/m.umap")
            .exists()
    );
}

const POLICY: &str =
    "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\", \"Source/b.cpp\"]\n";

#[test]
fn a_valid_policy_commit_is_pushed_and_then_enforced() {
    let (env, ws) = seeded();
    commit_local(&env, &ws, "alice", ".pyn/pyn.toml", POLICY, "policy");
    let out = env.ok(&ws, "alice", &["push"]);
    assert!(out.contains("main -> main"), "{out}");
    assert!(!env.ok(&ws, "alice", &["status"]).contains("local commit"));

    // Source/b.cpp is exclusive now: an edit pushed without the lock is refused.
    env.ok(&ws, "alice", &["update"]);
    env.ok(&ws, "alice", &["lock", "Source/b.cpp"]);
    commit_local(&env, &ws, "alice", "Source/b.cpp", "bee2", "edit b");
    env.ok(&ws, "alice", &["unlock", "Source/b.cpp"]);
    let err = env.fails(&ws, "alice", &["push"]);
    assert!(err.contains("lock required"), "{err}");
}

#[test]
fn a_push_with_a_policy_commit_prints_the_versions_it_strands() {
    let (env, ws) = seeded();
    let other = clone_with(&env, "other", &["--local-store"]);
    env.server_branch(&other, "bob", "feature");
    commit_local(
        &env,
        &other,
        "bob",
        "Source/b.cpp",
        "feature bee",
        "feature",
    );
    env.ok(&other, "bob", &["push"]);

    commit_local(&env, &ws, "alice", ".pyn/pyn.toml", POLICY, "policy");
    let out = env.ok(&ws, "alice", &["push"]);
    assert!(
        out.contains("feature") && out.contains("Source/b.cpp"),
        "{out}"
    );
    assert!(out.contains("can no longer merge"), "{out}");
}

#[test]
fn a_push_that_makes_a_path_shared_reports_the_lock_it_released() {
    let (env, ws) = seeded();
    let other = clone_with(&env, "other", &[]);
    env.ok(&other, "bob", &["lock", "Content/m.umap"]);
    commit_local(
        &env,
        &ws,
        "alice",
        ".pyn/pyn.toml",
        "[meta]\ndefault = \"shared\"\n",
        "all shared",
    );
    let out = env.ok(&ws, "alice", &["push"]);
    assert!(
        out.contains("released bob's lock on Content/m.umap"),
        "{out}"
    );
    assert!(env.ok(&ws, "alice", &["locks"]).contains("no locks"));
}

/// Parses as TOML, so the local check lets it through; the server refuses the absolute path.
const SERVER_ONLY_INVALID: &str = "[exclusive]\npaths = [\"/Content\"]\n";

#[test]
fn an_invalid_policy_is_refused_whole_with_nothing_pushed() {
    let (env, ws) = seeded();
    let before = server_commits(&env, &ws);
    commit_local(&env, &ws, "alice", "Source/new.cpp", "fresh", "add");
    commit_local(
        &env,
        &ws,
        "alice",
        ".pyn/pyn.toml",
        SERVER_ONLY_INVALID,
        "bad policy",
    );
    let err = env.fails(&ws, "alice", &["push"]);
    assert!(
        err.contains("[rejected]") && err.contains("invalid policy"),
        "{err}"
    );
    assert!(err.contains("nothing was pushed"), "{err}");
    assert!(err.contains("pyn reset"), "{err}");
    assert_eq!(server_commits(&env, &ws), before);
    assert_eq!(
        git(&ws, &["rev-parse", "origin/main"]),
        git(&ws, &["rev-parse", "main~2"]),
    );

    // The way out: drop the bad commit, keep the file to fix, commit and push.
    let out = env.ok(&ws, "alice", &["reset", "HEAD~1"]);
    assert!(out.contains("1 local commit(s)"), "{out}");
    assert_eq!(
        std::fs::read_to_string(ws.join(".pyn/pyn.toml")).unwrap(),
        SERVER_ONLY_INVALID
    );
    assert!(
        env.ok(&ws, "alice", &["status"]).contains("pyn.toml"),
        "the change is back in the work tree"
    );
    commit_local(&env, &ws, "alice", ".pyn/pyn.toml", POLICY, "good policy");
    env.ok(&ws, "alice", &["push"]);
    // The add and the good policy, plus the server's own commit converting the policy's paths.
    assert_eq!(server_commits(&env, &ws), before + 3);
}

#[test]
fn reset_soft_keeps_the_changes_staged_and_hard_restores_the_files() {
    let (env, ws) = seeded();
    commit_local(&env, &ws, "alice", "Source/a.cpp", "edited\n", "edit");
    commit_local(&env, &ws, "alice", "Source/new.cpp", "fresh", "add");
    env.ok(&ws, "alice", &["reset", "--soft", "HEAD~2"]);
    let status = env.ok(&ws, "alice", &["status"]);
    assert!(
        status.contains("Source/a.cpp") && status.contains("Source/new.cpp"),
        "{status}"
    );
    assert!(!status.contains("local commit"), "{status}");
    env.ok(&ws, "alice", &["commit", "-m", "again"]);
    assert_eq!(
        git(&ws, &["rev-list", "--count", "origin/main..main"]),
        "1\n"
    );

    let err = env.fails(&ws, "alice", &["reset", "--hard", "HEAD~1"]);
    assert!(
        err.contains("no terminal") && err.contains("--yes") && err.contains("Nothing was changed"),
        "{err}"
    );
    assert!(ws.join("Source/new.cpp").exists());
    env.ok(&ws, "alice", &["reset", "--hard", "--yes", "HEAD~1"]);
    assert_eq!(
        std::fs::read_to_string(ws.join("Source/a.cpp")).unwrap(),
        "one\ntwo\nthree\n"
    );
    assert!(!ws.join("Source/new.cpp").exists());
    assert_eq!(
        git(&ws, &["rev-parse", "main"]),
        git(&ws, &["rev-parse", "origin/main"])
    );
    let err = env.fails(&ws, "alice", &["reset", "HEAD~1"]);
    assert!(err.contains("published") || err.contains("before"), "{err}");
}

#[test]
fn a_policy_commit_from_someone_without_the_policy_permission_is_refused() {
    let env = common::start_with_accounts(&["alice", "bob"]);
    let home = env.dir("home");
    env.ok(&home, "alice", &["repo", "create", "game"]);
    env.ok(
        &home,
        "alice",
        &["member", "set", "bob", "writer", "--repo", "alice/game"],
    );
    let token = env.ok(
        &home,
        "alice",
        &[
            "token",
            "create",
            "narrow",
            "--permissions",
            "contents:write,locks:write",
            "--repos",
            "alice/game",
        ],
    );
    let token = token.trim();
    let run = |ws: &Path, args: &[&str]| env.run_with_token(ws, token, args);
    let source = env.source("alice/game");
    let ws = env.dir("bobws");
    let cloned = run(
        &home,
        &[
            "clone",
            "--local-store",
            source.as_str(),
            ws.to_str().unwrap(),
        ],
    );
    assert!(cloned.status.success(), "{cloned:?}");
    let ws = pyn_git::canonicalize(&ws).unwrap();
    let out = run(&ws, &["lock", ".pyn/pyn.toml"]);
    assert!(out.status.success(), "{out:?}");
    let target = ws.join(".pyn/pyn.toml");
    #[allow(clippy::permissions_set_readonly_false)]
    {
        let mut perms = std::fs::metadata(&target).unwrap().permissions();
        perms.set_readonly(false);
        std::fs::set_permissions(&target, perms).unwrap();
    }
    std::fs::write(&target, POLICY).unwrap();
    for args in [vec!["add", ".pyn/pyn.toml"], vec!["commit", "-m", "policy"]] {
        let out = run(&ws, &args);
        assert!(out.status.success(), "{args:?}: {out:?}");
    }
    let count = |ws: &Path| {
        String::from_utf8_lossy(&run(ws, &["log", "--commits"]).stdout)
            .lines()
            .count()
    };
    let before = count(&ws);
    let pushed = run(&ws, &["push"]);
    assert!(!pushed.status.success());
    let err = String::from_utf8_lossy(&pushed.stderr);
    assert!(
        err.contains("[rejected]") && err.contains("forbidden"),
        "{err}"
    );
    assert!(err.contains("nothing was pushed"), "{err}");
    assert_eq!(count(&ws), before, "nothing reached the server");
}

#[test]
fn when_opted_out_fetch_pull_and_push_are_as_before() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one", None);
    let ws = clone_with(&env, "ws", &["--no-local-store"]);
    env.seed("alice", "Source/b.cpp", "bee", None);
    assert_eq!(env.ok(&ws, "alice", &["fetch"]), "updated 1 file(s)\n");
    env.seed("alice", "Source/c.cpp", "sea", None);
    assert_eq!(env.ok(&ws, "alice", &["pull"]), "updated 1 file(s)\n");
    let out = env.run(&ws, "alice", &["pull", "--rebase"]);
    assert_eq!(out.status.code(), Some(129));
    assert_eq!(
        env.ok(&ws, "alice", &["push"]),
        "Nothing to push: commits go straight to the server, so `pyn commit` has already published them.\n"
    );
    assert!(!store(&ws).exists());
}

/// A proxy to the real server that can alter the answer of the fetch route.
struct Proxy {
    url: String,
    tamper: Arc<AtomicBool>,
}

fn proxy(upstream: &str) -> Proxy {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let tamper = Arc::new(AtomicBool::new(false));
    let (flag, upstream) = (tamper.clone(), upstream.to_string());
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let (flag, upstream) = (flag.clone(), upstream.clone());
            std::thread::spawn(move || relay(conn, &upstream, &flag));
        }
    });
    Proxy { url, tamper }
}

fn relay(mut conn: TcpStream, upstream: &str, tamper: &AtomicBool) {
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    let (head_end, length) = loop {
        let n = conn.read(&mut buf).unwrap();
        raw.extend_from_slice(&buf[..n]);
        if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&raw[..at]).to_ascii_lowercase();
            let length = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .map_or(0, |v| v.trim().parse::<usize>().unwrap());
            break (at + 4, length);
        }
    };
    while raw.len() < head_end + length {
        let n = conn.read(&mut buf).unwrap();
        raw.extend_from_slice(&buf[..n]);
    }
    let head = String::from_utf8_lossy(&raw[..head_end]).into_owned();
    let mut lines = head.lines();
    let mut first = lines.next().unwrap().split(' ');
    let (method, path) = (first.next().unwrap(), first.next().unwrap());
    let client = reqwest::blocking::Client::new();
    let mut req = client.request(
        reqwest::Method::from_bytes(method.as_bytes()).unwrap(),
        format!("{upstream}{path}"),
    );
    for line in lines.filter(|l| !l.is_empty()) {
        let (k, v) = line.split_once(": ").unwrap();
        if !["host", "content-length", "connection"].contains(&k.to_ascii_lowercase().as_str()) {
            req = req.header(k, v);
        }
    }
    let resp = req.body(raw[head_end..].to_vec()).send().unwrap();
    let status = resp.status().as_u16();
    let mut body = resp.bytes().unwrap().to_vec();
    if path.ends_with("/fetch") && tamper.load(Ordering::SeqCst) {
        let mut json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        if let Some(tree) = json["commits"][0]["trees"][0]["data"].as_str() {
            use base64::Engine;
            let engine = base64::engine::general_purpose::STANDARD;
            let mut bytes = engine.decode(tree).unwrap();
            let last = bytes.len() - 1;
            bytes[last] ^= 1;
            json["commits"][0]["trees"][0]["data"] = engine.encode(bytes).into();
        }
        body = serde_json::to_vec(&json).unwrap();
    }
    if path.ends_with("/fetch/packed") && tamper.load(Ordering::SeqCst) {
        body = tampered_pack(&body);
    }
    let _ = write!(
        conn,
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    let _ = conn.write_all(&body);
}

/// The pack with the last byte of its first tree flipped, under the tree's own id.
fn tampered_pack(pack: &[u8]) -> Vec<u8> {
    let mut raw = zstd::decode_all(&pack[8..]).unwrap();
    let (mut at, mut done) = (0, false);
    while !done && raw[at] != 0 {
        let len = u32::from_le_bytes(raw[at + 33..at + 37].try_into().unwrap()) as usize;
        if raw[at] == 2 && len > 0 {
            raw[at + 37 + len - 1] ^= 1;
            done = true;
        }
        at += 37 + len;
    }
    let mut out = pack[..8].to_vec();
    out.extend(zstd::encode_all(raw.as_slice(), 3).unwrap());
    out
}

#[test]
fn a_tampered_object_is_refused_and_nothing_is_stored() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one", None);
    let proxy = proxy(&env.url);
    let ws = env.dir("ws");
    let config = env.dir("proxy-config");
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_pyn"))
            .args(args)
            .current_dir(&ws)
            .env("PYN_SERVER", &proxy.url)
            .env("PYN_USER", "alice")
            .env("PYN_CONFIG_DIR", &config)
            .env("TZ", "UTC")
            .env_remove("PYN_TOKEN")
            .env_remove("PYN_DIR")
            .env("PYN_REPO", REPO)
            .output()
            .unwrap()
    };
    let source = format!("{}/{REPO}", proxy.url);
    let cloned = run(&["clone", "--local-store", &source, "."]);
    assert!(
        cloned.status.success(),
        "{}",
        String::from_utf8_lossy(&cloned.stderr)
    );
    let tracking = git(&ws, &["rev-parse", "origin/main"]);

    env.seed("alice", "Source/b.cpp", "bee", None);
    proxy.tamper.store(true, Ordering::SeqCst);
    let out = run(&["fetch"]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("does not match its content"), "{err}");
    assert_eq!(git(&ws, &["rev-parse", "origin/main"]), tracking);

    proxy.tamper.store(false, Ordering::SeqCst);
    let out = run(&["fetch"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_ne!(git(&ws, &["rev-parse", "origin/main"]), tracking);
}

fn parents(ws: &Path, rev: &str) -> Vec<String> {
    git(ws, &["rev-list", "--parents", "-n", "1", rev])
        .split_whitespace()
        .skip(1)
        .map(str::to_string)
        .collect()
}

fn diverge(env: &Env, ws: &Path) -> PathBuf {
    let other = clone_with(env, "other", &["--local-store"]);
    commit_local(
        env,
        &other,
        "alice",
        "Source/a.cpp",
        "ONE\ntwo\nthree\n",
        "first line",
    );
    env.ok(&other, "alice", &["push"]);
    commit_local(
        env,
        ws,
        "alice",
        "Source/a.cpp",
        "one\ntwo\nTHREE\n",
        "last line",
    );
    commit_local(env, ws, "alice", "Source/b.cpp", "bee2", "b");
    other
}

#[test]
fn a_non_fast_forward_pull_makes_a_merge_commit_and_push_sends_it() {
    let (env, ws) = seeded();
    diverge(&env, &ws);
    let local = git(&ws, &["rev-parse", "main"]);
    let err = env.fails(&ws, "alice", &["push"]);
    assert!(err.contains("non-fast-forward"), "{err}");

    let out = env.ok(&ws, "alice", &["pull"]);
    assert!(out.contains("Merge made by the 'ort' strategy."), "{out}");
    let merge = git(&ws, &["rev-parse", "main"]);
    let theirs = git(&ws, &["rev-parse", "origin/main"]);
    assert_eq!(parents(&ws, "main"), [local.trim(), theirs.trim()]);
    assert!(git(&ws, &["log", "-1", "--format=%s", "main"]).starts_with("Merge branch 'main' of "),);
    assert_eq!(
        std::fs::read_to_string(ws.join("Source/a.cpp")).unwrap(),
        "ONE\ntwo\nTHREE\n"
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("Source/b.cpp")).unwrap(),
        "bee2"
    );
    git(&ws, &["fsck", "--strict"]);
    // Git as the oracle for the result only.
    let oracle = git(
        &ws,
        &["merge-tree", "--write-tree", local.trim(), theirs.trim()],
    );
    assert_eq!(
        git(&ws, &["rev-parse", "main^{tree}"]),
        oracle.lines().next().unwrap().to_string() + "\n"
    );
    let status = env.ok(&ws, "alice", &["status"]);
    assert!(status.contains("local commit"), "{status}");

    let before = server_commits(&env, &ws);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(
        server_commits(&env, &ws),
        before + 3,
        "both local commits and the merge"
    );
    assert_eq!(server_head(&env, &ws), &merge.trim()[..10]);
    assert_eq!(git(&ws, &["rev-parse", "origin/main"]), merge);
    assert_eq!(env.ok(&ws, "alice", &["push"]), "Everything up-to-date\n");
    let third = clone_with(&env, "third", &[]);
    assert_eq!(
        std::fs::read_to_string(third.join("Source/a.cpp")).unwrap(),
        "ONE\ntwo\nTHREE\n"
    );
    assert_eq!(
        std::fs::read_to_string(third.join("Source/b.cpp")).unwrap(),
        "bee2"
    );
    let status = env.ok(&ws, "alice", &["status"]);
    assert!(!status.contains("local commit"), "{status}");
}

#[test]
fn a_pulled_merge_reports_no_merged_path_as_skipped_or_behind() {
    let (env, ws) = seeded();
    diverge(&env, &ws);
    let out = env.ok(&ws, "alice", &["pull"]);
    assert!(out.contains("Merge made"), "{out}");
    assert!(!out.lines().any(|l| l.starts_with("skipped ")), "{out}");
    let status: serde_json::Value =
        serde_json::from_str(&env.ok(&ws, "alice", &["--json", "status"])).unwrap();
    assert_eq!(status["counts"]["behind"], 0, "{status}");
    assert_eq!(status["unpublished_commits"], 3, "{status}");
    let update = env.ok(&ws, "alice", &["update"]);
    assert!(
        !update.lines().any(|l| l.starts_with("skipped ")),
        "{update}"
    );

    commit_local(&env, &ws, "alice", "Source/b.cpp", "bee3", "b again");
    env.seed("bob", "Source/b.cpp", "server bee", Some(1));
    let update = env.ok(&ws, "alice", &["update"]);
    assert!(
        update
            .lines()
            .any(|l| l.starts_with("skipped Source/b.cpp")),
        "{update}"
    );
}

#[test]
fn reset_takes_origin_main_and_leaves_the_merge_recoverable() {
    let (env, ws) = seeded();
    diverge(&env, &ws);
    env.ok(&ws, "alice", &["pull"]);
    let merge = git(&ws, &["rev-parse", "main"]);
    let theirs = git(&ws, &["rev-parse", "origin/main"]);
    assert_ne!(merge, theirs);

    let err = env.fails(&ws, "alice", &["reset", "--hard", "--yes", "origin/nope"]);
    assert!(err.contains("not a commit"), "{err}");
    assert_eq!(git(&ws, &["rev-parse", "main"]), merge);

    let out = env.ok(&ws, "alice", &["reset", "--hard", "--yes", "origin/main"]);
    assert!(out.contains("0 local commit(s)"), "{out}");
    assert_eq!(git(&ws, &["rev-parse", "main"]), theirs);
    assert_eq!(read(&ws, "Source/a.cpp"), "ONE\ntwo\nthree\n");
    assert_eq!(read(&ws, "Source/b.cpp"), "bee");
    let dropped = env.ok(
        &ws,
        "alice",
        &["show", "--no-patch", "--format=%H", "HEAD@{1}"],
    );
    assert_eq!(dropped, merge);
    let status = env.ok(&ws, "alice", &["status"]);
    assert!(!status.contains("local commit"), "{status}");
}

#[test]
fn reset_hard_to_origin_records_the_revisions_of_the_files_it_writes() {
    let (env, ws) = seeded();
    commit_local(&env, &ws, "alice", "Source/a.cpp", "local\n", "local");
    env.seed("bob", "Content/m.umap", "map2", Some(1));
    // Two files with content that is not here yet and is the same.
    for path in ["Source/n.cpp", "Source/o.cpp"] {
        env.seed("bob", path, "new\n", None);
    }
    env.ok(&ws, "alice", &["fetch"]);

    env.ok(&ws, "alice", &["reset", "--hard", "--yes", "origin/main"]);
    assert_eq!(read(&ws, "Content/m.umap"), "map2");
    assert_eq!(read(&ws, "Source/n.cpp"), "new\n");
    assert_eq!(read(&ws, "Source/o.cpp"), "new\n");
    assert_eq!(read(&ws, "Source/a.cpp"), "one\ntwo\nthree\n");
    let status: serde_json::Value =
        serde_json::from_str(&env.ok(&ws, "alice", &["--json", "status"])).unwrap();
    assert_eq!(status["counts"]["behind"], 0, "{status}");
    assert_eq!(status["counts"]["modified"], 0, "{status}");
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
}

#[test]
fn show_picks_a_parent_of_a_merge_and_diffs_against_each() {
    let (env, ws) = seeded();
    diverge(&env, &ws);
    env.ok(&ws, "alice", &["pull"]);
    let local = git(&ws, &["rev-parse", "main^1"]);
    let theirs = git(&ws, &["rev-parse", "main^2"]);
    let check = |env: &Env| {
        let first = env.ok(&ws, "alice", &["show", "HEAD^1"]);
        assert!(first.contains(local.trim()), "{first}");
        let second = env.ok(&ws, "alice", &["show", "HEAD^2"]);
        assert!(second.contains(theirs.trim()), "{second}");
        let err = env.fails(&ws, "alice", &["show", "HEAD^3"]);
        assert!(err.contains("no parent 3"), "{err}");
        let merge = env.ok(&ws, "alice", &["show"]);
        let (p1, p2) = (
            merge.find("diff against parent 1 (").expect(&merge),
            merge.find("diff against parent 2 (").expect(&merge),
        );
        assert!(p1 < p2, "{merge}");
        assert!(
            merge[p2..].contains("-bee") && merge[p2..].contains("+bee2"),
            "{merge}"
        );
    };
    check(&env);
    env.ok(&ws, "alice", &["push"]);
    check(&env);
}

#[test]
fn a_pulled_merge_adopts_an_exclusive_path_only_the_server_changed() {
    let (env, ws) = seeded();
    let other = clone_with(&env, "other", &["--local-store"]);
    env.ok(&other, "bob", &["lock", "Content/m.umap"]);
    commit_local(&env, &other, "bob", "Content/m.umap", "map by bob", "map");
    env.ok(&other, "bob", &["push"]);
    commit_local(&env, &ws, "alice", "Source/b.cpp", "bee2", "b");

    let out = env.ok(&ws, "alice", &["pull"]);
    assert!(out.contains("Merge made"), "{out}");
    assert_eq!(parents(&ws, "main").len(), 2);
    assert_eq!(
        std::fs::read_to_string(ws.join("Content/m.umap")).unwrap(),
        "map by bob"
    );
    env.ok(&ws, "alice", &["push"]);
    let third = clone_with(&env, "third", &[]);
    assert_eq!(
        std::fs::read_to_string(third.join("Content/m.umap")).unwrap(),
        "map by bob"
    );
    assert_eq!(
        std::fs::read_to_string(third.join("Source/b.cpp")).unwrap(),
        "bee2"
    );
    assert!(
        env.ok(&ws, "alice", &["locks"]).trim().is_empty()
            || !env.ok(&ws, "alice", &["locks"]).contains("m.umap")
    );
}

#[test]
fn a_diverged_exclusive_path_conflicts_and_its_stale_local_version_cannot_be_locked() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    commit_local(
        &env,
        &ws,
        "alice",
        "Content/m.umap",
        "map by alice",
        "alice's map",
    );
    env.ok(&ws, "alice", &["unlock", "Content/m.umap"]);
    let other = clone_with(&env, "other", &["--local-store"]);
    env.ok(&other, "bob", &["lock", "Content/m.umap"]);
    commit_local(
        &env,
        &other,
        "bob",
        "Content/m.umap",
        "map by bob",
        "bob's map",
    );
    env.ok(&other, "bob", &["push"]);

    let local = git(&ws, &["rev-parse", "main"]);
    let err = env.fails(&ws, "alice", &["pull"]);
    assert!(
        err.contains("Content/m.umap") && err.contains("exclusive") && err.contains("pyn lock"),
        "{err}"
    );
    assert_eq!(git(&ws, &["rev-parse", "main"]), local);
    assert_eq!(
        std::fs::read_to_string(ws.join("Content/m.umap")).unwrap(),
        "map by alice"
    );
    env.ok(&ws, "alice", &["pull", "--abort"]);
    let err = env.fails(&ws, "alice", &["pull", "--rebase"]);
    assert!(err.contains("Content/m.umap"), "{err}");
    env.ok(&ws, "alice", &["pull", "--abort"]);

    let err = env.fails(&ws, "alice", &["lock", "Content/m.umap"]);
    assert!(
        err.contains("stale_base") && err.contains("pyn pull"),
        "the local version is based on the older revision: {err}"
    );
    let err = env.fails(&ws, "alice", &["pull"]);
    assert!(err.contains("CONFLICT (exclusive)"), "{err}");
    env.ok(&ws, "alice", &["pull", "--abort"]);
    assert_eq!(
        read(&clone_with(&env, "third", &[]), "Content/m.umap"),
        "map by bob"
    );
}

#[test]
fn a_stale_local_commit_cannot_take_the_lock_or_overwrite_a_newer_revision() {
    let (env, ws) = seeded();
    let other = clone_with(&env, "other", &["--local-store"]);
    env.ok(&other, "bob", &["lock", "Content/m.umap"]);
    commit_local(
        &env,
        &other,
        "bob",
        "Content/m.umap",
        "map by bob",
        "bob's map",
    );
    env.ok(&other, "bob", &["push"]);
    commit_local(
        &env,
        &ws,
        "alice",
        "Content/m.umap",
        "map by alice",
        "stale",
    );

    let err = env.fails(&ws, "alice", &["lock", "Content/m.umap"]);
    assert!(
        err.contains("stale_base") && err.contains("pyn pull"),
        "{err}"
    );
    env.ok(&ws, "alice", &["fetch"]);
    let err = env.fails(&ws, "alice", &["lock", "Content/m.umap"]);
    assert!(err.contains("stale_base"), "after a fetch too: {err}");
    let err = env.fails(&ws, "alice", &["push"]);
    assert!(
        err.contains("non-fast-forward") || err.contains("lock"),
        "{err}"
    );

    let err = env.fails(&ws, "alice", &["pull"]);
    assert!(
        err.contains("CONFLICT (exclusive): Content/m.umap") && !err.contains("Kept your version"),
        "{err}"
    );
    assert_eq!(
        read(&clone_with(&env, "third", &[]), "Content/m.umap"),
        "map by bob",
        "nothing overwrote the newer revision"
    );

    env.ok(
        &ws,
        "alice",
        &["checkout", "--ours", "--", "Content/m.umap"],
    );
    env.ok(&ws, "alice", &["add", "Content/m.umap"]);
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    env.ok(&ws, "alice", &["commit"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(
        read(&clone_with(&env, "fourth", &[]), "Content/m.umap"),
        "map by alice",
        "keeping the local version is a choice made after seeing the newer one"
    );
}

#[test]
fn a_local_commit_based_on_the_current_revision_takes_the_lock() {
    let (env, ws) = seeded();
    commit_local(&env, &ws, "alice", "Content/m.umap", "map by alice", "map");
    let out = env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    assert!(out.contains("locked Content/m.umap"), "{out}");
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(
        read(&clone_with(&env, "other", &[]), "Content/m.umap"),
        "map by alice"
    );
}

#[test]
fn pull_keeps_the_version_of_a_lock_taken_on_the_current_revision() {
    let (env, ws) = seeded();
    commit_local(&env, &ws, "alice", "Source/b.cpp", "bee2", "b");
    let other = clone_with(&env, "other", &["--local-store"]);
    env.ok(&other, "bob", &["lock", "Content/m.umap"]);
    commit_local(
        &env,
        &other,
        "bob",
        "Content/m.umap",
        "map by bob",
        "bob's map",
    );
    env.ok(&other, "bob", &["push"]);

    env.ok(&ws, "alice", &["update"]);
    assert_eq!(read(&ws, "Content/m.umap"), "map by bob");
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    commit_local(
        &env,
        &ws,
        "alice",
        "Content/m.umap",
        "bob's map, edited",
        "on r2",
    );
    let out = env.ok(&ws, "alice", &["pull"]);
    assert!(out.contains("Kept your version of Content/m.umap"), "{out}");
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(
        read(&clone_with(&env, "third", &[]), "Content/m.umap"),
        "bob's map, edited"
    );
}

#[test]
fn a_push_keeps_the_lock_on_an_exclusive_path_it_leaves_unchanged() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    let held = env.ok(&ws, "alice", &["locks"]);
    assert!(held.contains("Content/m.umap"), "{held}");

    commit_local(&env, &ws, "alice", "Source/b.cpp", "bee2", "main");
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(
        env.ok(&ws, "alice", &["locks"]),
        held,
        "after a push to main"
    );

    env.ok(&ws, "alice", &["switch", "-c", "feature"]);
    commit_local(&env, &ws, "alice", "Source/a.cpp", "feature\n", "feature");
    env.ok(
        &ws,
        "alice",
        &["push", "--set-upstream", "origin", "feature"],
    );
    assert_eq!(
        env.ok(&ws, "alice", &["locks"]),
        held,
        "after creating a branch"
    );
    commit_local(&env, &ws, "alice", "Source/b.cpp", "bee3", "more");
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(env.ok(&ws, "alice", &["locks"]), held, "after a push to it");

    commit_local(&env, &ws, "alice", "Content/m.umap", "map2", "map");
    env.ok(&ws, "alice", &["push"]);
    let locks = env.ok(&ws, "alice", &["locks"]);
    assert!(
        !locks.contains("Content/m.umap"),
        "a push that changes it releases it: {locks}"
    );
}

#[test]
fn a_merged_push_still_needs_the_lock_for_the_local_exclusive_change() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    commit_local(
        &env,
        &ws,
        "alice",
        "Content/m.umap",
        "map by alice",
        "alice's map",
    );
    let other = clone_with(&env, "other", &["--local-store"]);
    commit_local(&env, &other, "bob", "Source/b.cpp", "bee by bob", "b");
    env.ok(&other, "bob", &["push"]);
    env.ok(&ws, "alice", &["pull"]);
    env.ok(&ws, "alice", &["unlock", "Content/m.umap"]);
    let err = env.fails(&ws, "alice", &["push"]);
    assert!(err.contains("lock required"), "{err}");
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    env.ok(&ws, "alice", &["push"]);
}

// Checks Unix permission bits.
#[cfg(unix)]
#[test]
fn a_held_lock_keeps_the_file_writable_through_a_local_commit_and_modes_stay_private() {
    use std::os::unix::fs::PermissionsExt;
    let (env, ws) = seeded();
    let mode = |p: &str| std::fs::metadata(ws.join(p)).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        mode("Content/m.umap") & 0o222,
        0,
        "read-only before the lock"
    );
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    assert_eq!(
        mode("Content/m.umap") & 0o022,
        0,
        "not writable by group or others"
    );
    assert_ne!(mode("Content/m.umap") & 0o200, 0);
    commit_local(&env, &ws, "alice", "Content/m.umap", "map2", "map");
    assert_ne!(
        mode("Content/m.umap") & 0o200,
        0,
        "still writable under the lock"
    );
    env.ok(&ws, "alice", &["unlock", "Content/m.umap"]);
    assert_eq!(mode("Content/m.umap") & 0o222, 0);
}

#[test]
fn committing_an_unchanged_exclusive_path_says_there_is_nothing_to_commit() {
    let (env, ws) = seeded();
    let err = env.fails(&ws, "alice", &["commit", "Content/m.umap", "-m", "x"]);
    assert!(err.contains("nothing to commit"), "{err}");
    assert!(!err.contains("lock_required"), "{err}");
}

#[test]
fn a_locally_added_file_is_not_shown_as_revision_zero() {
    let (env, ws) = seeded();
    commit_local(&env, &ws, "alice", "Source/new.cpp", "fresh", "add");
    let status = env.ok(&ws, "alice", &["status"]);
    assert!(
        status.contains("Source/new.cpp") && !status.contains("r0"),
        "{status}"
    );
}

#[test]
fn log_and_show_cover_unpublished_local_commits() {
    let (env, ws) = seeded();
    commit_local(
        &env,
        &ws,
        "alice",
        "Source/a.cpp",
        "one\nTWO\nthree\n",
        "local edit",
    );
    let local = git(&ws, &["rev-parse", "main"]);
    let log = env.ok(&ws, "alice", &["log", "--commits"]);
    let first = log.lines().nth(1).unwrap();
    assert!(
        first.starts_with(&local[..10]) && first.contains("local edit"),
        "{log}"
    );
    assert!(log.contains("seed"), "server history follows: {log}");

    let shown = env.ok(&ws, "alice", &["show"]);
    assert!(
        shown.contains(&local) && shown.contains("local edit"),
        "{shown}"
    );
    assert!(shown.contains("-two") && shown.contains("+TWO"), "{shown}");
    let by_hash = env.ok(&ws, "alice", &["show", &local[..10]]);
    assert_eq!(by_hash, shown);

    env.ok(&ws, "alice", &["push"]);
    let log = env.ok(&ws, "alice", &["log", "--commits"]);
    assert_eq!(log.matches("local edit").count(), 1, "{log}");
}

fn read(ws: &Path, path: &str) -> String {
    std::fs::read_to_string(ws.join(path)).unwrap()
}

fn write(ws: &Path, path: &str, text: &str) {
    let target = ws.join(path);
    if target.exists() {
        let mut perms = std::fs::metadata(&target).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        std::fs::set_permissions(&target, perms).unwrap();
    }
    std::fs::write(target, text).unwrap();
}

/// A local commit and a pushed commit from another clone that change the first line of `Source/a.cpp` differently,
/// and a clean change on each side.
fn clash(env: &Env, ws: &Path) {
    let other = clone_with(env, "other", &["--local-store"]);
    commit_local(
        env,
        &other,
        "bob",
        "Source/a.cpp",
        "theirs\ntwo\nthree\n",
        "t",
    );
    commit_local(env, &other, "bob", "Source/new.cpp", "fresh", "new");
    env.ok(&other, "bob", &["push"]);
    commit_local(env, ws, "alice", "Source/a.cpp", "mine\ntwo\nthree\n", "m");
    commit_local(env, ws, "alice", "Source/b.cpp", "bee2", "b");
}

#[test]
fn a_conflicted_pull_leaves_markers_and_is_concluded_with_add_and_commit() {
    let (env, ws) = seeded();
    clash(&env, &ws);
    let local = git(&ws, &["rev-parse", "main"]);
    let err = env.fails(&ws, "alice", &["pull"]);
    assert!(
        err.contains("CONFLICT (content): Merge conflict in Source/a.cpp")
            && err.contains("pyn add")
            && err.contains("pyn commit")
            && err.contains("pyn pull --abort"),
        "{err}"
    );
    assert_eq!(
        git(&ws, &["rev-parse", "main"]),
        local,
        "the branch has not moved"
    );
    assert_eq!(
        read(&ws, "Source/a.cpp"),
        "<<<<<<< HEAD\nmine\n||||||| base\none\n=======\ntheirs\n>>>>>>> origin/main\ntwo\nthree\n"
    );
    assert_eq!(
        read(&ws, "Source/new.cpp"),
        "fresh",
        "clean changes are in the tree"
    );
    assert_eq!(read(&ws, "Source/b.cpp"), "bee2");

    let status = env.ok(&ws, "alice", &["status"]);
    assert!(
        status.contains("unmerged (both modified)") && status.contains("You have unmerged paths"),
        "{status}"
    );
    assert!(
        env.ok(&ws, "alice", &["status", "--short"])
            .contains("UU Source/a.cpp")
    );
    for command in [["pull"], ["fetch"], ["push"]] {
        let err = env.fails(&ws, "alice", &command);
        assert!(err.contains("not concluded"), "{err}");
    }
    let err = env.fails(&ws, "alice", &["commit"]);
    assert!(
        err.contains("unmerged") && err.contains("Source/a.cpp"),
        "{err}"
    );

    write(&ws, "Source/a.cpp", "mine and theirs\ntwo\nthree\n");
    env.ok(&ws, "alice", &["add", "Source/a.cpp"]);
    let out = env.ok(&ws, "alice", &["commit"]);
    assert!(out.contains("Merge made"), "{out}");
    let (theirs, merge) = (
        git(&ws, &["rev-parse", "origin/main"]),
        git(&ws, &["rev-parse", "main"]),
    );
    assert_eq!(parents(&ws, "main"), [local.trim(), theirs.trim()]);
    assert!(git(&ws, &["log", "-1", "--format=%s", "main"]).starts_with("Merge branch 'main' of "));
    assert_eq!(read(&ws, "Source/a.cpp"), "mine and theirs\ntwo\nthree\n");
    git(&ws, &["fsck", "--strict"]);
    let status = env.ok(&ws, "alice", &["status"]);
    assert!(
        !status.contains("unmerged") && !status.contains("You have"),
        "{status}"
    );

    env.ok(&ws, "alice", &["push"]);
    assert_eq!(git(&ws, &["rev-parse", "origin/main"]), merge);
    let third = clone_with(&env, "third", &[]);
    assert_eq!(
        read(&third, "Source/a.cpp"),
        "mine and theirs\ntwo\nthree\n"
    );
    assert_eq!(read(&third, "Source/new.cpp"), "fresh");
}

#[test]
fn aborting_a_conflicted_pull_puts_everything_back_and_loses_nothing() {
    let (env, ws) = seeded();
    clash(&env, &ws);
    write(&ws, "Source/untouched.txt", "kept");
    let local = git(&ws, &["rev-parse", "main"]);
    env.fails(&ws, "alice", &["pull"]);
    write(&ws, "Source/a.cpp", "half way\n");
    env.ok(&ws, "alice", &["add", "Source/a.cpp"]);

    let out = env.ok(&ws, "alice", &["pull", "--abort"]);
    assert!(out.contains("given up"), "{out}");
    assert_eq!(git(&ws, &["rev-parse", "main"]), local);
    assert_eq!(read(&ws, "Source/a.cpp"), "mine\ntwo\nthree\n");
    assert_eq!(read(&ws, "Source/b.cpp"), "bee2");
    assert!(!ws.join("Source/new.cpp").exists());
    assert_eq!(read(&ws, "Source/untouched.txt"), "kept");
    let status = env.ok(&ws, "alice", &["status"]);
    assert!(
        !status.contains("unmerged") && !status.contains("You have"),
        "{status}"
    );
    assert!(status.contains("2 local commit(s)"), "{status}");
    assert!(
        env.fails(&ws, "alice", &["pull", "--abort"])
            .contains("no pull in progress")
    );

    let again = env.fails(&ws, "alice", &["pull"]);
    assert!(again.contains("CONFLICT"), "{again}");
    env.ok(&ws, "alice", &["merge", "--abort"]);
    assert_eq!(read(&ws, "Source/a.cpp"), "mine\ntwo\nthree\n");
}

#[test]
fn a_side_can_be_taken_and_a_deleted_file_is_a_resolution() {
    let (env, ws) = seeded();
    clash(&env, &ws);
    env.fails(&ws, "alice", &["pull"]);
    env.ok(
        &ws,
        "alice",
        &["checkout", "--theirs", "--", "Source/a.cpp"],
    );
    assert_eq!(read(&ws, "Source/a.cpp"), "theirs\ntwo\nthree\n");
    env.ok(&ws, "alice", &["add", "Source/a.cpp"]);
    env.ok(&ws, "alice", &["commit", "-m", "take theirs"]);
    assert_eq!(read(&ws, "Source/a.cpp"), "theirs\ntwo\nthree\n");
    assert!(git(&ws, &["log", "-1", "--format=%s", "main"]).starts_with("take theirs"));
    env.ok(&ws, "alice", &["push"]);

    let env2 = start();
    env2.seed("alice", "Source/a.cpp", "one\n", None);
    env2.seed("alice", "Source/b.cpp", "bee", None);
    let ws2 = clone_with(&env2, "ws", &["--local-store"]);
    let other = clone_with(&env2, "other", &["--local-store"]);
    delete_local(&env2, &other, "bob", "Source/b.cpp", "drop b");
    env2.ok(&other, "bob", &["push"]);
    commit_local(&env2, &ws2, "alice", "Source/b.cpp", "bee edited", "edit b");
    let err = env2.fails(&ws2, "alice", &["pull"]);
    assert!(
        err.contains("CONFLICT (modify/delete): Source/b.cpp"),
        "{err}"
    );
    assert_eq!(read(&ws2, "Source/b.cpp"), "bee edited");
    std::fs::remove_file(ws2.join("Source/b.cpp")).unwrap();
    env2.ok(&ws2, "alice", &["add", "Source/b.cpp"]);
    env2.ok(&ws2, "alice", &["commit"]);
    assert!(!ws2.join("Source/b.cpp").exists());
    env2.ok(&ws2, "alice", &["push"]);
    assert!(
        !clone_with(&env2, "third", &[])
            .join("Source/b.cpp")
            .exists()
    );
}

#[test]
fn an_exclusive_conflict_is_resolved_by_choosing_a_side_under_the_lock() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    commit_local(
        &env,
        &ws,
        "alice",
        "Content/m.umap",
        "map by alice",
        "alice's map",
    );
    env.ok(&ws, "alice", &["unlock", "Content/m.umap"]);
    let other = clone_with(&env, "other", &["--local-store"]);
    env.ok(&other, "bob", &["lock", "Content/m.umap"]);
    commit_local(
        &env,
        &other,
        "bob",
        "Content/m.umap",
        "map by bob",
        "bob's map",
    );
    env.ok(&other, "bob", &["push"]);
    commit_local(&env, &ws, "alice", "Source/b.cpp", "bee2", "b");

    let err = env.fails(&ws, "alice", &["pull"]);
    assert!(
        err.contains("CONFLICT (exclusive): Content/m.umap") && err.contains("pyn lock"),
        "{err}"
    );
    assert_eq!(read(&ws, "Content/m.umap"), "map by alice");
    assert!(env.ok(&ws, "alice", &["status"]).contains("unmerged"));

    env.ok(
        &ws,
        "alice",
        &["checkout", "--theirs", "--", "Content/m.umap"],
    );
    assert_eq!(read(&ws, "Content/m.umap"), "map by bob");
    env.ok(&ws, "alice", &["add", "Content/m.umap"]);
    // The server's own content concludes the merge with no lock.
    env.ok(&ws, "alice", &["commit"]);
    assert_eq!(parents(&ws, "main").len(), 2);
    // Her earlier commit of the map is pushed too, and that needs the lock.
    let err = env.fails(&ws, "alice", &["push"]);
    assert!(err.contains("lock required"), "{err}");
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(
        read(&clone_with(&env, "third", &[]), "Content/m.umap"),
        "map by bob"
    );
}

fn rebase_clash(env: &Env, ws: &Path) {
    let other = clone_with(env, "other", &["--local-store"]);
    commit_local(
        env,
        &other,
        "bob",
        "Source/a.cpp",
        "theirs\ntwo\nthree\n",
        "t",
    );
    env.ok(&other, "bob", &["push"]);
    commit_local(env, ws, "alice", "Source/b.cpp", "bee2", "b first");
    commit_local(
        env,
        ws,
        "alice",
        "Source/a.cpp",
        "mine\ntwo\nthree\n",
        "a second",
    );
    commit_local(env, ws, "alice", "Source/c.cpp", "cee", "c third");
}

#[test]
fn a_conflicted_rebase_stops_and_is_continued_with_the_resolution() {
    let (env, ws) = seeded();
    rebase_clash(&env, &ws);
    let err = env.fails(&ws, "alice", &["pull", "--rebase"]);
    assert!(
        err.contains("could not apply")
            && err.contains("a second")
            && err.contains("commit 2 of 3"),
        "{err}"
    );
    assert!(
        err.contains("pyn pull --continue") && err.contains("--skip") && err.contains("--abort"),
        "{err}"
    );
    assert!(read(&ws, "Source/a.cpp").contains("<<<<<<< HEAD\ntheirs\n"));
    assert!(read(&ws, "Source/a.cpp").contains(">>>>>>> "));
    assert_eq!(read(&ws, "Source/b.cpp"), "bee2");
    assert!(
        !ws.join("Source/c.cpp").exists(),
        "the commit after the stop is not applied yet"
    );
    let status = env.ok(&ws, "alice", &["status"]);
    assert!(
        status.contains("rebasing") && status.contains("unmerged"),
        "{status}"
    );

    let err = env.fails(&ws, "alice", &["pull", "--continue"]);
    assert!(err.contains("unmerged"), "{err}");
    write(&ws, "Source/a.cpp", "both\ntwo\nthree\n");
    env.ok(&ws, "alice", &["add", "Source/a.cpp"]);
    let out = env.ok(&ws, "alice", &["pull", "--continue"]);
    assert!(out.contains("Rebased 3 local commit(s)"), "{out}");
    assert_eq!(read(&ws, "Source/c.cpp"), "cee");
    assert_eq!(
        git(&ws, &["rev-list", "--count", "origin/main..main"]),
        "3\n"
    );
    assert_eq!(
        git(&ws, &["log", "--format=%s", "origin/main..main"]),
        "c third\na second\nb first\n"
    );
    assert_eq!(
        git(&ws, &["cat-file", "blob", "main:Source/a.cpp"]),
        "both\ntwo\nthree\n"
    );
    git(&ws, &["fsck", "--strict"]);
    assert!(!env.ok(&ws, "alice", &["status"]).contains("rebasing"));
    env.ok(&ws, "alice", &["push"]);
    let third = clone_with(&env, "third", &[]);
    assert_eq!(read(&third, "Source/a.cpp"), "both\ntwo\nthree\n");
    assert_eq!(read(&third, "Source/c.cpp"), "cee");
}

#[test]
fn a_rebase_can_skip_the_conflicting_commit_or_be_aborted() {
    let (env, ws) = seeded();
    rebase_clash(&env, &ws);
    let local = git(&ws, &["rev-parse", "main"]);
    env.fails(&ws, "alice", &["pull", "--rebase"]);
    let out = env.ok(&ws, "alice", &["pull", "--skip"]);
    assert!(
        out.contains("Rebased 2 local commit(s)") && out.contains("dropped"),
        "{out}"
    );
    assert_eq!(read(&ws, "Source/a.cpp"), "theirs\ntwo\nthree\n");
    assert_eq!(read(&ws, "Source/b.cpp"), "bee2");
    assert_eq!(read(&ws, "Source/c.cpp"), "cee");
    assert_eq!(
        git(&ws, &["log", "--format=%s", "origin/main..main"]),
        "c third\nb first\n"
    );

    let (env, ws) = seeded();
    rebase_clash(&env, &ws);
    let local2 = git(&ws, &["rev-parse", "main"]);
    env.fails(&ws, "alice", &["pull", "--rebase"]);
    write(&ws, "Source/a.cpp", "scribble\n");
    env.ok(&ws, "alice", &["add", "Source/a.cpp"]);
    env.ok(&ws, "alice", &["pull", "--abort"]);
    assert_eq!(git(&ws, &["rev-parse", "main"]), local2);
    assert_eq!(read(&ws, "Source/a.cpp"), "mine\ntwo\nthree\n");
    assert_eq!(read(&ws, "Source/b.cpp"), "bee2");
    assert_eq!(read(&ws, "Source/c.cpp"), "cee");
    assert!(!env.ok(&ws, "alice", &["status"]).contains("unmerged"));
    let _ = local;
}

/// Two clones commit the same change at the start of a wall-clock second, so both get the same commit id.
/// Branch names are derived from `names` so a retried attempt never recreates an existing branch.
fn identical_pair(env: &Env, names: [&str; 2]) -> Option<[PathBuf; 2]> {
    let ws = names.map(|n| clone_with(env, n, &["--local-store"]));
    for (w, branch) in ws.iter().zip(names) {
        env.server_branch(w, "alice", branch);
    }
    let into_second = u64::from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_millis(),
    );
    std::thread::sleep(std::time::Duration::from_millis(1000 - into_second));
    for w in &ws {
        commit_local(env, w, "alice", "Source/a.cpp", "same\n", "same change");
    }
    let ids = ws.clone().map(|w| git(&w, &["rev-parse", "HEAD"]));
    (ids[0] == ids[1]).then_some(ws)
}

#[test]
fn a_commit_identical_to_one_pushed_on_another_branch_is_pushed() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one\ntwo\nthree\n", None);
    let mut pair = None;
    for attempt in 0..10 {
        pair = identical_pair(&env, [&format!("a{attempt}"), &format!("b{attempt}")]);
        if pair.is_some() {
            break;
        }
    }
    let [one, two] = pair.expect("two identical commits in one second");
    env.ok(&one, "alice", &["push"]);
    let out = env.ok(&two, "alice", &["push"]);
    assert!(!out.contains("rejected"), "{out}");
    let log = |ws: &Path| env.ok(ws, "alice", &["log", "--commits", "--limit", "1"]);
    assert_eq!(log(&one), log(&two));
}

const SOURCE_POLICY: &str =
    "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\", \"Source/\"]\n";

fn policy_over_a_teammates_edit() -> (Env, PathBuf) {
    let (env, ws) = seeded();
    let other = clone_with(&env, "other", &["--local-store"]);
    commit_local(&env, &other, "bob", "Source/a.cpp", "bob's edit\n", "bob");
    env.ok(&other, "bob", &["push"]);
    commit_local(&env, &ws, "alice", ".pyn/pyn.toml", SOURCE_POLICY, "policy");
    (env, ws)
}

#[test]
fn a_pulled_merge_pushes_a_policy_that_makes_a_teammates_edited_path_exclusive() {
    let (env, ws) = policy_over_a_teammates_edit();
    env.ok(&ws, "alice", &["pull"]);
    env.ok(&ws, "alice", &["push"]);
    let third = clone_with(&env, "third", &[]);
    assert_eq!(
        std::fs::read_to_string(third.join("Source/a.cpp")).unwrap(),
        "bob's edit\n"
    );
}

#[test]
fn a_rebased_pull_pushes_a_policy_that_makes_a_teammates_edited_path_exclusive() {
    let (env, ws) = policy_over_a_teammates_edit();
    env.ok(&ws, "alice", &["pull", "--rebase"]);
    env.ok(&ws, "alice", &["push"]);
    let third = clone_with(&env, "third", &[]);
    assert_eq!(
        std::fs::read_to_string(third.join("Source/a.cpp")).unwrap(),
        "bob's edit\n"
    );
}

#[cfg(unix)]
fn writable(ws: &Path, path: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(ws.join(path))
        .unwrap()
        .permissions()
        .mode()
        & 0o222
        != 0
}

#[cfg(unix)]
#[test]
fn a_push_that_releases_the_lock_on_a_new_exclusive_path_leaves_it_read_only() {
    let (env, ws) = seeded();
    std::fs::create_dir_all(ws.join("Content")).unwrap();
    std::fs::write(ws.join("Content/fresh.uasset"), "x").unwrap();
    env.ok(&ws, "alice", &["add", "Content/fresh.uasset"]);
    env.ok(&ws, "alice", &["lock", "Content/fresh.uasset"]);
    env.ok(&ws, "alice", &["commit", "-m", "fresh"]);
    assert!(writable(&ws, "Content/fresh.uasset"), "under the lock");
    env.ok(&ws, "alice", &["push"]);
    assert!(!env.ok(&ws, "alice", &["locks"]).contains("fresh.uasset"));
    assert!(!writable(&ws, "Content/fresh.uasset"));
    assert!(writable(&ws, "Source/a.cpp"), "shared files stay writable");
}

#[cfg(unix)]
#[test]
fn a_pushed_policy_that_makes_a_path_exclusive_leaves_it_read_only() {
    let (env, ws) = seeded();
    assert!(writable(&ws, "Source/b.cpp"));
    commit_local(&env, &ws, "alice", ".pyn/pyn.toml", POLICY, "policy");
    env.ok(&ws, "alice", &["push"]);
    assert!(
        !writable(&ws, "Source/b.cpp"),
        "exclusive now, with no lock"
    );
    assert!(writable(&ws, "Source/a.cpp"), "still shared");
    let status = env.ok(&ws, "alice", &["status"]);
    let row = status.lines().find(|l| l.contains("Source/b.cpp"));
    assert!(row.is_none_or(|r| r.starts_with("exclusive")), "{status}");
}

#[cfg(unix)]
#[test]
fn a_pushed_policy_that_turns_the_read_only_default_off_makes_exclusive_files_writable() {
    let (env, ws) = seeded();
    assert!(!writable(&ws, "Content/m.umap"));
    let policy = "[meta]\ndefault = \"shared\"\nexclusive_read_only = false\n[exclusive]\npaths = [\"Content/\"]\n";
    commit_local(&env, &ws, "alice", ".pyn/pyn.toml", policy, "policy");
    env.ok(&ws, "alice", &["push"]);
    assert!(writable(&ws, "Content/m.umap"));
}

#[test]
fn a_policy_that_does_not_parse_is_refused_at_commit() {
    let (env, ws) = seeded();
    std::fs::create_dir_all(ws.join(".pyn")).unwrap();
    std::fs::write(ws.join(".pyn/pyn.toml"), "this is not [valid toml").unwrap();
    env.ok(&ws, "alice", &["add", ".pyn/pyn.toml"]);
    let err = env.fails(&ws, "alice", &["commit", "-m", "bad policy"]);
    assert!(err.contains(".pyn/pyn.toml"), "{err}");
    assert!(
        !env.ok(&ws, "alice", &["status"]).contains("local commit"),
        "nothing was committed"
    );
}

#[test]
fn a_staged_new_path_shows_the_mode_the_policy_gives_it() {
    let (env, ws) = seeded();
    commit_local(&env, &ws, "alice", ".pyn/pyn.toml", POLICY, "policy");
    env.ok(&ws, "alice", &["push"]);
    std::fs::write(ws.join("Content/fresh.uasset"), "x").unwrap();
    std::fs::write(ws.join("notes.txt"), "x").unwrap();
    env.ok(&ws, "alice", &["add", "Content/fresh.uasset", "notes.txt"]);
    let status = env.ok(&ws, "alice", &["status"]);
    let mode = |path: &str| {
        status
            .lines()
            .find(|l| l.ends_with(path))
            .and_then(|l| l.split_whitespace().next())
            .map(str::to_string)
    };
    assert_eq!(
        mode("Content/fresh.uasset").as_deref(),
        Some("exclusive"),
        "{status}"
    );
    assert_eq!(mode("notes.txt").as_deref(), Some("shared"), "{status}");
}

fn staged_paths(env: &Env, ws: &Path) -> Vec<String> {
    let status: serde_json::Value =
        serde_json::from_str(&env.ok(ws, "alice", &["status", "--json"])).unwrap();
    status["files"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["staged"] != "-")
        .map(|f| format!("{} {}", f["path"], f["staged"]))
        .collect()
}

#[test]
fn aborting_a_conflicted_pull_leaves_nothing_staged() {
    for (rebase, add) in [(false, false), (false, true), (true, false), (true, true)] {
        let (env, ws) = seeded();
        if rebase {
            rebase_clash(&env, &ws);
        } else {
            clash(&env, &ws);
        }
        write(&ws, "Source/untouched.txt", "kept");
        let pull: &[&str] = if rebase {
            &["pull", "--rebase"]
        } else {
            &["pull"]
        };
        env.fails(&ws, "alice", pull);
        if add {
            write(&ws, "Source/a.cpp", "resolved\ntwo\nthree\n");
            env.ok(&ws, "alice", &["add", "Source/a.cpp"]);
        }
        env.ok(&ws, "alice", &["pull", "--abort"]);
        assert_eq!(
            staged_paths(&env, &ws),
            Vec::<String>::new(),
            "rebase {rebase}, add {add}"
        );
        assert_eq!(read(&ws, "Source/a.cpp"), "mine\ntwo\nthree\n");
    }
}

#[test]
fn a_stale_path_commit_is_local_and_merges_at_pull() {
    let (env, ws) = seeded();
    let other = clone_with(&env, "other", &["--local-store"]);
    std::fs::write(other.join("Source/a.cpp"), "one\ntwo\nTHREE\n").unwrap();
    env.ok(&other, "alice", &["commit", "-m", "x", "Source/a.cpp"]);
    env.ok(&other, "alice", &["push"]);

    std::fs::write(ws.join("Source/a.cpp"), "ONE\ntwo\nthree\n").unwrap();
    env.ok(&ws, "alice", &["commit", "-m", "y", "Source/a.cpp"]);
    env.fails(&ws, "alice", &["push"]);
    env.ok(&ws, "alice", &["pull"]);
    assert_eq!(read(&ws, "Source/a.cpp"), "ONE\ntwo\nTHREE\n");
    env.ok(&ws, "alice", &["push"]);
}

#[test]
fn a_stale_path_commit_without_the_local_store_suggests_update() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one", None);
    let ws = clone_with(&env, "ws", &["--no-local-store"]);
    env.seed("alice", "Source/a.cpp", "two", Some(1));
    std::fs::write(ws.join("Source/a.cpp"), "mine").unwrap();
    let err = env.fails(&ws, "alice", &["commit", "-m", "y", "Source/a.cpp"]);
    assert!(
        err.contains("stale_base") && err.contains("pyn update"),
        "{err}"
    );
    assert!(!err.contains("pyn pull"), "{err}");
}

#[test]
fn a_new_file_merged_over_one_since_deleted_needs_the_lock_to_be_pushed() {
    const NEW: &str = "Content/n.umap";
    let (env, ws) = seeded();
    let other = clone_with(&env, "other", &["--local-store"]);
    commit_local(&env, &other, "bob", NEW, "theirs", "add");
    env.ok(&other, "bob", &["push"]);
    env.ok(&other, "bob", &["lock", NEW]);
    delete_local(&env, &other, "bob", NEW, "drop");
    env.ok(&other, "bob", &["push"]);

    commit_local(&env, &ws, "alice", NEW, "mine", "add mine");
    env.ok(&ws, "alice", &["pull"]);
    let err = env.fails(&ws, "alice", &["push"]);
    assert!(err.contains("pyn lock"), "{err}");

    env.ok(&other, "bob", &["lock", NEW]);
    let err = env.fails(&ws, "alice", &["push"]);
    assert!(err.contains("locked by someone else"), "{err}");
    env.ok(&other, "bob", &["unlock", NEW]);
    env.ok(&ws, "alice", &["lock", NEW]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(read(&clone_with(&env, "third", &[]), NEW), "mine");
}

#[test]
fn an_edited_file_kept_over_its_deletion_still_needs_the_lock() {
    const MAP: &str = "Content/m.umap";
    let (env, ws) = seeded();
    let other = clone_with(&env, "other", &["--local-store"]);
    env.ok(&other, "bob", &["lock", MAP]);
    delete_local(&env, &other, "bob", MAP, "drop");
    env.ok(&other, "bob", &["push"]);

    commit_local(&env, &ws, "alice", MAP, "mine", "edit");
    env.fails(&ws, "alice", &["pull"]);
    env.ok(&ws, "alice", &["add", MAP]);
    env.ok(&ws, "alice", &["commit"]);
    let status = env.ok(&ws, "alice", &["status"]);
    let row = status.lines().find(|l| l.contains(MAP)).unwrap();
    assert!(row.contains("needs lock to push"), "{status}");

    let err = env.fails(&ws, "alice", &["push"]);
    assert!(
        err.contains("pyn lock") && err.contains("push again") && !err.contains("pyn pull"),
        "{err}"
    );
    env.ok(&ws, "alice", &["lock", MAP]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(read(&clone_with(&env, "third", &[]), MAP), "mine");
}

#[test]
fn a_file_added_again_on_the_server_is_not_replaced_by_that_merge_without_a_lock() {
    const NEW: &str = "Content/n.umap";
    let (env, ws) = seeded();
    let other = clone_with(&env, "other", &["--local-store"]);
    commit_local(&env, &other, "bob", NEW, "theirs", "add");
    env.ok(&other, "bob", &["push"]);
    env.ok(&other, "bob", &["lock", NEW]);
    delete_local(&env, &other, "bob", NEW, "drop");
    env.ok(&other, "bob", &["push"]);

    commit_local(&env, &ws, "alice", NEW, "mine", "add mine");
    env.ok(&ws, "alice", &["pull"]);
    env.ok(&other, "bob", &["lock", NEW]);
    commit_local(&env, &other, "bob", NEW, "live", "add again");
    env.ok(&other, "bob", &["push"]);

    env.fails(&ws, "alice", &["push"]);
    let err = env.fails(&ws, "alice", &["pull"]);
    assert!(err.contains("CONFLICT (exclusive)"), "{err}");
    assert_eq!(read(&clone_with(&env, "third", &[]), NEW), "live");
}

#[test]
fn status_works_after_merging_commits_the_upstream_does_not_have() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["switch", "-c", "feature"]);
    commit_local(&env, &ws, "alice", "Content/n.umap", "new", "add");
    env.ok(&ws, "alice", &["push", "-u", "origin", "feature"]);
    env.ok(&ws, "alice", &["switch", "main"]);
    commit_local(&env, &ws, "alice", "Source/a.cpp", "mine", "own");
    env.ok(
        &ws,
        "alice",
        &["branch", "--set-upstream-to=origin/feature"],
    );
    env.ok(&ws, "alice", &["pull"]);
    env.ok(&ws, "alice", &["branch", "--set-upstream-to=origin/main"]);
    let status = env.ok(&ws, "alice", &["status"]);
    assert!(
        status.contains("Content/n.umap") && !status.contains("needs lock"),
        "{status}"
    );
}

/// Waits for the next second, so that commits made after it are dated later than those before it.
fn next_second() {
    let into = chrono::Utc::now().timestamp_subsec_millis();
    std::thread::sleep(std::time::Duration::from_millis(
        1010 - u64::from(into % 1000),
    ));
}

const ON_B: &str = "Source/b.cpp";

fn push_topic(env: &Env, ws: &Path) {
    env.ok(ws, "alice", &["push", "--set-upstream", "origin", "topic"]);
}

/// A commit by bob on the server's main, fetched into `ws`.
fn others_on_main(env: &Env, ws: &Path, message: &str) {
    let bob = clone_with(env, "bob", &["--local-store"]);
    commit_local(env, &bob, "bob", ON_B, "theirs", message);
    env.ok(&bob, "bob", &["push"]);
    env.ok(ws, "alice", &["fetch"]);
}

/// Merges a main fetched with `theirs` into a topic with `mine`, the older of the two.
fn merge_main_into_topic(env: &Env, ws: &Path) {
    commit_local(env, ws, "alice", "Source/c.cpp", "c", "mine");
    next_second();
    others_on_main(env, ws, "theirs");
    env.ok(ws, "alice", &["merge", "origin/main", "-m", "joined"]);
}

/// Merges a local branch with `side`, the older of the two, into a topic whose `pushed` the server has.
fn merge_side_into_pushed(env: &Env, ws: &Path) {
    env.ok(ws, "alice", &["switch", "-c", "side"]);
    commit_local(env, ws, "alice", "Source/c.cpp", "c", "side");
    env.ok(ws, "alice", &["switch", "topic"]);
    next_second();
    commit_local(env, ws, "alice", ON_B, "bee2", "pushed");
    push_topic(env, ws);
    env.ok(ws, "alice", &["merge", "side", "-m", "joined"]);
}

#[test]
fn log_lists_exactly_head_for_a_branch_with_no_upstream() {
    type Steps = fn(&Env, &Path);
    // (case, steps on `topic`, HEAD's commits above main as git orders them, those that change Source/b.cpp, alice's)
    type Case = (
        &'static str,
        Steps,
        &'static [&'static str],
        &'static [&'static str],
        &'static [&'static str],
    );
    let cases: [Case; 9] = [
        (
            "unrelated branch of the same name on the server",
            |env, ws| {
                commit_local(env, ws, "alice", ON_B, "bee2", "alice topic");
                let bob = clone_with(env, "bob", &["--local-store"]);
                env.ok(&bob, "bob", &["switch", "-c", "topic"]);
                commit_local(env, &bob, "bob", ON_B, "bob", "bob topic");
                env.ok(&bob, "bob", &["push", "--set-upstream", "origin", "topic"]);
                env.ok(ws, "alice", &["fetch"]);
            },
            &["alice topic"],
            &["alice topic"],
            &["alice topic"],
        ),
        (
            "the server holds HEAD",
            |env, ws| {
                commit_local(env, ws, "alice", ON_B, "bee2", "first");
                commit_local(env, ws, "alice", ON_B, "bee3", "second");
                push_topic(env, ws);
            },
            &["second", "first"],
            &["second", "first"],
            &["second", "first"],
        ),
        (
            "server ahead of HEAD",
            |env, ws| {
                commit_local(env, ws, "alice", ON_B, "bee2", "first");
                push_topic(env, ws);
                let bob = clone_with(env, "bob", &["--local-store"]);
                env.ok(&bob, "bob", &["switch", "topic"]);
                commit_local(env, &bob, "bob", ON_B, "bee3", "second");
                env.ok(&bob, "bob", &["push"]);
                env.ok(ws, "alice", &["fetch"]);
            },
            &["first"],
            &["first"],
            &["first"],
        ),
        (
            "HEAD ahead of the server",
            |env, ws| {
                commit_local(env, ws, "alice", ON_B, "bee2", "first");
                push_topic(env, ws);
                commit_local(env, ws, "alice", "Source/c.cpp", "c", "second");
                commit_local(env, ws, "alice", ON_B, "bee4", "third");
            },
            &["third", "second", "first"],
            &["third", "first"],
            &["third", "second", "first"],
        ),
        (
            "never published",
            |env, ws| commit_local(env, ws, "alice", ON_B, "bee2", "mine"),
            &["mine"],
            &["mine"],
            &["mine"],
        ),
        (
            "fetched main merged in",
            merge_main_into_topic,
            &["joined", "theirs", "mine"],
            &["theirs"],
            &["joined", "mine"],
        ),
        (
            "local branch merged into a published commit",
            merge_side_into_pushed,
            &["joined", "pushed", "side"],
            &["pushed"],
            &["joined", "pushed", "side"],
        ),
        (
            "rebased onto a fetched main",
            |env, ws| {
                commit_local(env, ws, "alice", "Source/c.cpp", "c", "mine");
                others_on_main(env, ws, "theirs");
                env.ok(ws, "alice", &["rebase", "origin/main"]);
            },
            &["mine", "theirs"],
            &["theirs"],
            &["mine"],
        ),
        (
            "detached at a merge",
            |env, ws| {
                merge_main_into_topic(env, ws);
                env.ok(ws, "alice", &["checkout", "--detach"]);
            },
            &["joined", "theirs", "mine"],
            &["theirs"],
            &["joined", "mine"],
        ),
    ];
    for (case, steps, expected, on_b, by_alice) in cases {
        let (env, ws) = seeded();
        let lines = |args: &[&str]| -> Vec<String> {
            let out = env.ok(&ws, "alice", args);
            out.lines().map(str::to_string).collect()
        };
        let above = |expected: &[&str], base: &[String]| -> Vec<String> {
            let top = expected.iter().map(|m| m.to_string());
            top.chain(base.iter().cloned()).collect()
        };
        let forms: [(&[&str], &[&str]); 3] = [
            (&["log", "--format=%s"], expected),
            (&["log", "--format=%s", "--author", "alice"], by_alice),
            (&["log", "--format=%s", "--", ON_B], on_b),
        ];
        let base = forms.map(|(args, _)| lines(args));
        env.ok(&ws, "alice", &["switch", "-c", "topic"]);
        steps(&env, &ws);
        if !case.starts_with("detached") {
            env.run(&ws, "alice", &["branch", "--unset-upstream"]);
        }

        for ((args, expected), base) in forms.iter().zip(&base) {
            assert_eq!(lines(args), above(expected, base), "{case}: {args:?}");
        }
        let all = above(expected, &base[0]);
        let first = lines(&["log", "--format=%s", "-n", "2"]);
        assert_eq!(first, all[..2], "{case}");
        let grep = lines(&["log", "--format=%s", "--grep", expected[0]]);
        assert_eq!(grep, expected[..1], "{case}");
        let table = lines(&["log", "--commits"]);
        assert_eq!(table.len(), all.len() + 1, "{case}: {table:?}");
        for (line, message) in table[1..].iter().zip(&all) {
            assert!(line.ends_with(message.as_str()), "{case}: {table:?}");
        }
        let summaries = |args: &[&str]| -> Vec<String> {
            let doc: serde_json::Value = serde_json::from_str(&env.ok(&ws, "alice", args)).unwrap();
            let entries = doc["entries"].as_array().unwrap().iter();
            entries
                .map(|e| e["summary"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(summaries(&["log", "--json"]), all, "{case}");
        let path = summaries(&["log", "--json", ON_B]);
        assert_eq!(path, above(on_b, &base[2]), "{case}");
        let rows = lines(&["log", ON_B]);
        assert_eq!(rows.len(), path.len() + 1, "{case}: {rows:?}");
        for (row, message) in rows[1..].iter().zip(&path) {
            assert!(row.ends_with(message.as_str()), "{case}: {rows:?}");
        }
    }
}

#[test]
fn log_with_an_upstream_lists_all_of_head_and_the_servers_newer_commits() {
    let (env, ws) = seeded();
    let bob = clone_with(&env, "bob", &["--local-store"]);
    commit_local(&env, &ws, "alice", "Source/c.cpp", "c", "mine");
    next_second();
    env.ok(&bob, "bob", &["switch", "-c", "feature"]);
    commit_local(&env, &bob, "bob", ON_B, "theirs", "theirs");
    env.ok(&bob, "bob", &["push", "-u", "origin", "feature"]);
    env.ok(&ws, "alice", &["fetch"]);
    env.ok(&ws, "alice", &["merge", "origin/feature", "-m", "joined"]);
    // The policy makes Source/a.cpp exclusive: its conversion revision is in a commit that changes no content.
    env.ok(&bob, "bob", &["switch", "main"]);
    let policy = "[exclusive]\npaths = [\"Source/a.cpp\", \"*.umap\"]\n";
    commit_local(&env, &bob, "alice", ".pyn/pyn.toml", policy, "lock a");
    env.ok(&bob, "alice", &["push"]);
    env.ok(&bob, "alice", &["pull"]);

    let rows = |ws: &Path, args: &[&str]| -> Vec<String> {
        let out = env.ok(ws, "alice", &[&["log"], args].concat());
        out.lines().map(str::to_string).collect()
    };
    let made = rows(&bob, &["--format=%H %s"]);
    let made = made.iter().find_map(|r| r.strip_suffix(" lock a")).unwrap();
    let converted = format!("Convert to exclusive: policy {}", &made[..12]);
    let newer = [converted.as_str(), "lock a"];
    let seeds = ["seed"; 3];
    let head = [&["joined"], &newer[..], &["theirs", "mine"], &seeds].concat();
    assert_eq!(rows(&ws, &["--format=%s"]), head);
    let by_alice = [&["joined"], &newer[..], &["mine"], &seeds].concat();
    assert_eq!(rows(&ws, &["--format=%s", "--author", "alice"]), by_alice);
    // Before and after the conversion is part of HEAD.
    for ws in [&ws, &bob] {
        let a = rows(ws, &["Source/a.cpp"]);
        let ids: Vec<&str> = a[1..]
            .iter()
            .filter_map(|l| l.split_whitespace().nth(1))
            .collect();
        // The seed is from when the path was shared, so only the conversion has a number for sure.
        assert!(ids.len() == 2 && ids[0].starts_with('r'), "{a:?}");
        let a = rows(ws, &["--format=%s", "--", "Source/a.cpp"]);
        assert_eq!(a, [newer[0], "seed"]);
    }
    let b = rows(&ws, &["--filter", "b.cpp"]);
    assert!(b.len() == 4 && b[2].contains("theirs"), "{b:?}");
}

/// Gives the newest commit of `main` in `ws` a time `seconds` earlier, as a machine whose clock is behind would.
fn set_back(ws: &Path, seconds: i64) {
    let repo = pyn_git::Repository::open_git_dir(store(ws), None).unwrap();
    let (objects, algorithm) = (repo.objects().unwrap(), repo.algorithm());
    let tip = repo.refs().resolve("refs/heads/main").unwrap().unwrap();
    let body = objects.read(&tip).unwrap().data;
    let mut commit = pyn_object::Commit::parse(algorithm, &body).unwrap();
    commit.author.time -= seconds;
    commit.committer.time -= seconds;
    let body = commit.encode(algorithm).unwrap();
    let id = objects.write(pyn_object::Kind::Commit, &body).unwrap();
    repo.refs().update("refs/heads/main", &id).unwrap();
}

#[test]
fn log_lists_a_merged_commit_of_a_clock_behind_once_and_in_place() {
    let (env, ws) = seeded();
    let bob = clone_with(&env, "bob", &["--local-store"]);
    commit_local(&env, &bob, "bob", ON_B, "theirs", "theirs");
    set_back(&bob, 100);
    env.ok(&bob, "bob", &["push"]);
    commit_local(&env, &ws, "alice", "Source/c.cpp", "c", "mine");
    env.ok(&ws, "alice", &["fetch"]);
    env.ok(&ws, "alice", &["merge", "origin/main", "-m", "joined"]);

    let listed = |args: &[&str]| -> Vec<String> {
        let out = env.ok(&ws, "alice", &[&["log"], args].concat());
        out.split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|w| ["joined", "mine", "seed", "theirs"].contains(w))
            .map(str::to_string)
            .collect()
    };
    let all = ["joined", "mine", "seed", "seed", "seed", "theirs"];
    for form in ["--format=%s", "--commits", "--json"] {
        assert_eq!(listed(&[form]), all, "{form}");
    }
    let filters: [(&[&str], &[&str]); 4] = [
        (&["--format=%s", "--grep", "s"], &all[2..]),
        (
            &["--format=%s", "--author", "alice"],
            &["joined", "mine", "seed", "seed", "seed"],
        ),
        (&["--format=%s", "--", ON_B], &["seed", "theirs"]),
        (&[ON_B], &["seed", "theirs"]),
    ];
    for (args, expected) in filters {
        assert_eq!(listed(args), expected, "{args:?}");
    }
    // A merge of separate changes has no row of its own.
    assert_eq!(listed(&[]), all[1..]);
}

#[test]
fn log_fills_its_limit_past_the_merges_the_upstream_has_and_head_lacks() {
    let (env, ws) = seeded();
    let bob = clone_with(&env, "bob", &["--local-store"]);
    for side in ["side1", "side2", "side3", "side4"] {
        env.ok(&bob, "bob", &["switch", "-c", side]);
        let path = format!("Source/{side}.cpp");
        commit_local(&env, &bob, "bob", &path, side, side);
        env.ok(&bob, "bob", &["switch", "main"]);
        env.ok(&bob, "bob", &["merge", "--no-ff", side, "-m", "joined"]);
    }
    for path in ["Source/x.cpp", "Source/y.cpp", "Source/z.cpp"] {
        std::fs::write(bob.join(path), "x").unwrap();
        env.ok(&bob, "bob", &["add", path]);
    }
    env.ok(&bob, "bob", &["commit", "-m", "three files"]);
    env.ok(&bob, "bob", &["push"]);

    let rows = |args: &[&str]| -> Vec<String> {
        let out = env.ok(&ws, "alice", &[&["log"], args].concat());
        out.lines().skip(1).map(str::to_string).collect()
    };
    env.ok(&ws, "alice", &["fetch"]);
    for (pull, filter) in [
        (false, &[][..]),
        (false, &["--filter", "*.cpp"]),
        (true, &[]),
        (true, &["--filter", "*.cpp"]),
    ] {
        if pull {
            env.ok(&ws, "alice", &["pull"]);
        }
        let all = rows(filter);
        let seeds = if filter.is_empty() { 3 } else { 2 };
        // Each merge lists the file it brought in, its difference against its first parent.
        assert_eq!(all.len(), 3 + 4 + 4 + seeds, "{all:?}");
        for limit in 1..all.len() {
            let some = rows(&[&["-n", &limit.to_string()], filter].concat());
            assert_eq!(some, all[..limit], "{filter:?} {limit}");
        }
    }
}

#[test]
fn log_of_another_repository_does_not_read_this_ones_store() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["repo", "create", "alice/other"]);
    let home = env.dir("home");
    let file = home.join("x");
    std::fs::write(&file, "x").unwrap();
    let file = file.to_str().unwrap();
    let args = ["commit", "x.txt", "--file", file, "-m", "elsewhere"];
    env.ok(
        &home,
        "alice",
        &[&["--repo", "alice/other"], &args[..]].concat(),
    );
    let nowhere = [("PYN_SERVER", "http://127.0.0.1:1")];
    for form in [&[][..], &["--commits"], &["--format=%s"], &["--json"]] {
        let args = [&["--repo", "alice/other", "log"], form].concat();
        let out = env.ok(&ws, "alice", &args);
        assert!(out.contains("elsewhere"), "{form:?}: {out}");
        assert!(!out.contains("seed"), "{form:?}: {out}");
        let offline = env.run_with_vars(&ws, "alice", &args, "UTC", &nowhere);
        assert_eq!(offline.status.code(), Some(128), "{form:?}: {offline:?}");
    }
}

#[test]
fn log_asks_the_server_for_pages_however_sparse_the_matches() {
    let (env, ws) = seeded();
    for n in 0..24 {
        let path = if n % 4 == 0 { "Data/x.dat" } else { ON_B };
        commit_local(&env, &ws, "alice", path, &n.to_string(), &format!("c{n}"));
    }
    env.ok(&ws, "alice", &["push"]);
    // Policy commits, which may hold a revision of any path and here do not.
    for n in 0..8 {
        let policy =
            format!("[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"*.umap\"]\n# {n}\n");
        commit_local(&env, &ws, "alice", ".pyn/pyn.toml", &policy, "policy");
    }
    env.ok(&ws, "alice", &["push"]);
    env.ok(&ws, "alice", &["pull"]);

    let all = ["c20", "c16", "c12", "c8", "c4", "c0"];
    let cases: [(&[&str], &[&str]); 6] = [
        (&["--filter", "*.dat"], &all),
        (&["--filter", "*.dat", "-n", "3"], &all[..3]),
        (&["Data/x.dat"], &all),
        (&["-n", "2", "Data/x.dat"], &all[..2]),
        (&["--commits", "-n", "2", "--", "Data/x.dat"], &all[..2]),
        (&["--json", "-n", "2", "Data/x.dat"], &all[..2]),
    ];
    for (args, expected) in cases {
        env.take_requests();
        let out = env.ok(&ws, "alice", &[&["log"], args].concat());
        let asked = env.take_requests();
        // One page, and one for what the upstream has and HEAD lacks.
        assert!(asked.len() <= 2, "{args:?}: {asked:?}");
        let found: Vec<&str> = out
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|w| all.contains(w))
            .collect();
        assert_eq!(found, expected, "{args:?}: {out}");
    }
}

#[test]
fn log_lists_the_store_when_the_server_cannot_be_reached() {
    let (env, ws) = seeded();
    commit_local(&env, &ws, "alice", ON_B, "two", "pushed");
    env.ok(&ws, "alice", &["push"]);
    commit_local(&env, &ws, "alice", ON_B, "three", "mine");
    let offline = |args: &[&str]| {
        let nowhere = [("PYN_SERVER", "http://127.0.0.1:1")];
        env.run_with_vars(&ws, "alice", args, "UTC", &nowhere)
    };
    let both: &[&str] = &["mine", "pushed"];
    let forms: [(&[&str], &[&str]); 13] = [
        (&[], both),
        (&["--commits"], both),
        (&["--format=%s"], both),
        (&["--format=%s", "-p"], both),
        (&["--format=%s", "--author", "alice"], both),
        (&["--format=%s", "--grep", "push"], &["pushed"]),
        (&["--format=%s", "--", ON_B], both),
        (&["--format=%s", "HEAD~1"], &["pushed"]),
        (&["--format=%s", "HEAD~1..HEAD"], &["mine"]),
        (&["--ref", "main"], &["pushed"]),
        (&["--filter", "b.cpp"], both),
        (&[ON_B], both),
        (&["--json"], both),
    ];
    for upstream in [true, false] {
        if !upstream {
            env.ok(&ws, "alice", &["branch", "--unset-upstream"]);
        }
        for (form, expected) in &forms {
            let out = offline(&[&["log"], *form].concat());
            let (text, err) = (
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
            let case = format!("{form:?}, upstream {upstream}: {text}{err}");
            assert!(out.status.success(), "{case}");
            assert_eq!(err.matches("warning:").count(), 1, "{case}");
            let found: Vec<&str> = text
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|w| both.contains(w))
                .collect();
            assert_eq!(found, *expected, "{case}");
        }
        let out = offline(&["log", "--json", ON_B]);
        let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let first = doc["entries"][0].as_object().unwrap();
        assert_eq!(first["published"], false);
        let second = doc["entries"][1].as_object().unwrap();
        assert_eq!(second["published"], true);
        assert!(second["revision"].is_null() && second["mode"].is_null());
    }
    // A server that answers with a refusal is not one that cannot be reached.
    env.ok(
        &ws,
        "alice",
        &["branch", "--set-upstream-to", "origin/main"],
    );
    let bad = [("PYN_TOKEN", "pyn_revoked")];
    let refused = env.run_with_vars(&ws, "alice", &["log"], "UTC", &bad);
    assert!(!refused.status.success(), "{refused:?}");
    // Nor is one that answers without usable TLS, or an address no request can be made to.
    let untrusted = TlsServer::start(Speaks::Tls13, Before::Nothing);
    let outdated = TlsServer::start(Speaks::Tls12Only, Before::Nothing);
    let cases = [
        (format!("https://127.0.0.1:{}", untrusted.port), false),
        (format!("https://127.0.0.1:{}", outdated.port), false),
        (env.url.replace("http:", "https:"), false),
        ("pyn-test.invalid".to_string(), false),
        ("https://pyn-test.invalid".to_string(), true),
    ];
    for (server, offline) in cases {
        let vars = [("PYN_SERVER", server.as_str())];
        let out = env.run_with_vars(&ws, "alice", &["log"], "UTC", &vars);
        assert_eq!(out.status.success(), offline, "{server}: {out:?}");
        assert_eq!(out.stdout.is_empty(), !offline, "{server}: {out:?}");
    }
}
