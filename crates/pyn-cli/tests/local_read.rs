//! `pyn show <rev>:<path>`, `pyn show <rev>` and `pyn get --commit` read unpublished commits from the local store
//! first, then the server.

use crate::common;

use std::path::{Path, PathBuf};
use std::process::Command;

use common::{Env, REPO, start, start_with_repo_and_accounts};

fn seeded() -> (Env, PathBuf) {
    seeded_in(start())
}

fn seeded_in(env: Env) -> (Env, PathBuf) {
    env.seed("alice", "Source/a.cpp", "one", None);
    let ws = env.dir("ws");
    let source = env.source(REPO);
    env.ok(
        &env.dir("home"),
        "alice",
        &["clone", source.as_str(), ws.to_str().unwrap()],
    );
    (env, pyn_git::canonicalize(&ws).unwrap())
}

fn commit(env: &Env, ws: &Path, path: &str, text: &str, message: &str) {
    std::fs::write(ws.join(path), text).unwrap();
    env.ok(ws, "alice", &["add", path]);
    env.ok(ws, "alice", &["commit", "-m", message]);
}

fn rev_parse(ws: &Path, rev: &str) -> String {
    let out = Command::new(crate::gitsrv::program("git"))
        .arg("--git-dir")
        .arg(ws.join(".pyn/local_only/store"))
        .args(["rev-parse", rev])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn show_reads_a_file_at_head_and_at_an_unpublished_hash() {
    let (env, ws) = seeded();
    commit(&env, &ws, "Source/a.cpp", "two", "first local");
    commit(&env, &ws, "Source/a.cpp", "three", "second local");
    commit(&env, &ws, "Source/new.cpp", "fresh", "third local");
    let first = rev_parse(&ws, "main~2");

    let at = |rev: &str| env.ok(&ws, "alice", &["show", &format!("{rev}:Source/a.cpp")]);
    assert_eq!(at("HEAD"), "three");
    assert_eq!(at("HEAD~1"), "three");
    assert_eq!(at("HEAD~2"), "two");
    assert_eq!(
        at("HEAD~3"),
        "one",
        "a published commit read through the store"
    );
    assert_eq!(at(&first), "two");
    assert_eq!(at(&first[..12]), "two");
    assert_eq!(
        env.ok(&ws, "alice", &["show", "HEAD:Source/new.cpp"]),
        "fresh"
    );

    let shown = env.ok(&ws, "alice", &["show", &first[..12]]);
    assert!(shown.contains("first local"), "{shown}");
}

#[test]
fn a_path_missing_at_a_local_commit_fails() {
    let (env, ws) = seeded();
    let server = env.run(&ws, "alice", &["show", "HEAD:Source/none.cpp"]);
    commit(&env, &ws, "Source/a.cpp", "two", "local");
    let local = env.run(&ws, "alice", &["show", "HEAD:Source/none.cpp"]);
    assert!(!local.status.success() && !local.stderr.is_empty());
    assert_eq!(local.status.code(), server.status.code());
    env.fails(&ws, "alice", &["show", "HEAD:Source"]);
    env.fails(
        &ws,
        "alice",
        &["get", "Source/none.cpp", "--commit", "HEAD"],
    );
}

#[test]
fn get_commit_reads_local_and_published_commits() {
    let (env, ws) = seeded();
    commit(&env, &ws, "Source/a.cpp", "two", "local");
    let local = rev_parse(&ws, "main");
    let get = |rev: &str| env.ok(&ws, "alice", &["get", "Source/a.cpp", "--commit", rev]);
    assert_eq!(get("HEAD"), "two");
    assert_eq!(get(&local), "two");
    assert_eq!(get("HEAD~1"), "one");

    let out = ws.join("out.txt");
    env.ok(
        &ws,
        "alice",
        &[
            "get",
            "Source/a.cpp",
            "--commit",
            "HEAD",
            "-o",
            out.to_str().unwrap(),
        ],
    );
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "two");

    let sub = ws.join("Source");
    assert_eq!(
        env.ok(&sub, "alice", &["get", "a.cpp", "--commit", "HEAD"]),
        "two",
        "the path is relative to the working folder, as for get"
    );

    env.ok(&ws, "alice", &["push"]);
    assert_eq!(
        get(&local),
        "two",
        "the pushed commit, now read from the server"
    );
    assert_eq!(get("HEAD"), "two");
    assert!(
        !env.run(
            &ws,
            "alice",
            &["get", "Source/a.cpp", "--rev", "1", "--commit", "HEAD"]
        )
        .status
        .success()
    );
}

#[test]
fn a_local_commit_on_another_branch_is_found_by_hash() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    commit(&env, &ws, "Source/a.cpp", "topic", "on topic");
    let topic = rev_parse(&ws, "topic");
    env.ok(&ws, "alice", &["switch", "main"]);
    assert_eq!(
        env.ok(&ws, "alice", &["show", &format!("{topic}:Source/a.cpp")]),
        "topic"
    );
    assert_eq!(env.ok(&ws, "alice", &["show", "HEAD:Source/a.cpp"]), "one");
}

#[test]
fn a_local_tag_names_the_commit_to_read() {
    let (env, ws) = seeded();
    commit(&env, &ws, "Source/a.cpp", "two", "local");
    env.ok(&ws, "alice", &["tag", "v1"]);
    commit(&env, &ws, "Source/a.cpp", "three", "later");
    assert_eq!(env.ok(&ws, "alice", &["show", "v1:Source/a.cpp"]), "two");
    assert_eq!(
        env.ok(&ws, "alice", &["get", "Source/a.cpp", "--commit", "v1"]),
        "two"
    );
}

#[cfg(unix)]
#[test]
fn get_commit_output_keeps_the_mode_and_follows_folder_links() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let (env, ws) = seeded();
    let run = |out: &Path| {
        env.ok(
            &ws,
            "alice",
            &[
                "get",
                "Source/a.cpp",
                "--commit",
                "HEAD",
                "-o",
                out.to_str().unwrap(),
            ],
        )
    };

    let exe = ws.join("exe.sh");
    std::fs::write(&exe, "old").unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    run(&exe);
    assert_eq!(std::fs::read_to_string(&exe).unwrap(), "one");
    assert_eq!(
        std::fs::metadata(&exe).unwrap().permissions().mode() & 0o777,
        0o755
    );

    let real = env.dir("real");
    std::fs::create_dir_all(&real).unwrap();
    symlink(&real, ws.join("linked")).unwrap();
    run(&ws.join("linked/out.txt"));
    assert_eq!(
        std::fs::read_to_string(real.join("out.txt")).unwrap(),
        "one"
    );

    let target = ws.join("target.txt");
    std::fs::write(&target, "keep").unwrap();
    symlink(&target, ws.join("link.txt")).unwrap();
    run(&ws.join("link.txt"));
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
    assert_eq!(std::fs::read_to_string(ws.join("link.txt")).unwrap(), "one");
}

#[test]
fn head_is_the_local_branch_tip_over_unpushed_commits() {
    let (env, ws) = seeded();
    commit(&env, &ws, "Source/a.cpp", "two", "local");
    let file = ws.join("Source/a.cpp");

    std::fs::write(&file, "dirty").unwrap();
    env.ok(
        &ws,
        "alice",
        &["checkout", "--yes", "HEAD", "--", "Source/a.cpp"],
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "two");
    assert_eq!(env.ok(&ws, "alice", &["diff", "HEAD"]), "");

    let err = env.fails(&ws, "alice", &["update", "--revision", "HEAD"]);
    assert!(err.contains("`pyn checkout HEAD -- <path>`"), "{err}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "two");
}

#[test]
fn head_is_the_local_branch_tip_with_unpulled_commits() {
    let (env, ws) = seeded();
    env.seed("alice", "Source/a.cpp", "theirs", Some(1));
    let file = ws.join("Source/a.cpp");
    let head = |dir: &Path| env.ok(dir, "alice", &["show", "HEAD:Source/a.cpp"]);
    assert_eq!(head(&ws), "one");

    std::fs::write(&file, "dirty").unwrap();
    env.ok(
        &ws,
        "alice",
        &["checkout", "--yes", "HEAD", "--", "Source/a.cpp"],
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "one");
    env.ok(&ws, "alice", &["update", "--revision", "HEAD"]);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "one");

    // A clone run from inside this workspace reads the server's HEAD, not this one.
    let other = env.dir("other");
    let source = env.source(REPO);
    let into = other.to_str().unwrap();
    env.ok(
        &ws,
        "alice",
        &["clone", "--revision", "HEAD", source.as_str(), into],
    );
    assert_eq!(
        std::fs::read_to_string(other.join("Source/a.cpp")).unwrap(),
        "theirs"
    );
}

#[test]
fn head_without_a_local_store_is_the_server_tip() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one", None);
    let ws = env.dir("ws");
    let source = env.source(REPO);
    env.ok(
        &env.dir("home"),
        "alice",
        &[
            "clone",
            "--no-local-store",
            source.as_str(),
            ws.to_str().unwrap(),
        ],
    );
    env.seed("alice", "Source/a.cpp", "theirs", Some(1));
    assert_eq!(
        env.ok(&ws, "alice", &["show", "HEAD:Source/a.cpp"]),
        "theirs"
    );
    env.ok(
        &ws,
        "alice",
        &["checkout", "--yes", "HEAD", "--", "Source/a.cpp"],
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("Source/a.cpp")).unwrap(),
        "theirs"
    );
}

#[test]
fn log_from_head_lists_the_unpushed_commits() {
    let (env, ws) = seeded();
    env.seed("alice", "Source/b.cpp", "theirs", None);
    commit(&env, &ws, "Source/a.cpp", "two", "first local");
    commit(&env, &ws, "Source/a.cpp", "three", "second local");
    let log = |args: &[&str]| {
        let out = env.ok(&ws, "alice", &[&["log", "--format=%s"], args].concat());
        out.lines().map(str::to_string).collect::<Vec<_>>()
    };
    let locals = ["second local", "first local"];
    let all = ["second local", "first local", "seed"];
    assert_eq!(log(&["HEAD"]), all);
    assert_eq!(log(&["HEAD~1"]), all[1..]);
    assert_eq!(log(&["HEAD~2.."]), locals);
    assert_eq!(log(&["HEAD~1..HEAD"]), locals[..1]);
    assert_eq!(log(&["HEAD~2..HEAD~1"]), locals[1..]);
    assert_eq!(log(&["^HEAD~1", "HEAD"]), locals[..1]);
    assert_eq!(log(&["HEAD", "--", "Source/a.cpp"]), all);

    let short = env.ok(&ws, "alice", &["log", "--oneline", "HEAD"]);
    assert_eq!(short.lines().count(), 3, "{short}");
    let table = env.ok(&ws, "alice", &["log", "HEAD"]);
    assert_eq!(table.matches("(local)").count(), 2, "{table}");
}

/// `pushed` as last fetched, `mine` on top of it here, and `theirs` pushed since from another workspace.
fn behind_the_server() -> (Env, PathBuf) {
    let (env, ws) = seeded();
    commit(&env, &ws, "Source/a.cpp", "two", "pushed");
    env.ok(&ws, "alice", &["push"]);
    commit(&env, &ws, "Source/a.cpp", "three", "mine");
    let other = env.dir("other");
    env.ok(
        &env.dir("home"),
        "alice",
        &["clone", &env.source(REPO), other.to_str().unwrap()],
    );
    commit(&env, &other, "Source/a.cpp", "four", "theirs");
    env.ok(&other, "alice", &["push"]);
    (env, ws)
}

// What git 2.56 prints on an equal repository, recorded by hand, with the server and without it.
#[test]
fn show_reads_a_remote_tracking_name_at_the_fetched_tip() {
    let (env, ws) = behind_the_server();
    let table: [(&[&str], &str); 4] = [
        (
            &["--format=%s", "--name-status", "origin/main"],
            "pushed\n\nM\tSource/a.cpp\n",
        ),
        (
            &["--format=%s", "--name-status", "origin/main~1"],
            "seed\n\nA\tSource/a.cpp\n",
        ),
        (&["origin/main:Source/a.cpp"], "two"),
        (&["origin/main~1:Source/a.cpp"], "one"),
    ];
    for server in [env.url.as_str(), "http://127.0.0.1:1"] {
        for (args, printed) in table {
            let args = [&["show"], args].concat();
            let out = env.run_with_vars(&ws, "alice", &args, "UTC", &[("PYN_SERVER", server)]);
            assert!(out.status.success(), "{server} {args:?}: {out:?}");
            assert_eq!(String::from_utf8_lossy(&out.stdout), printed, "{args:?}");
        }
    }
    let get = ["get", "Source/a.cpp", "--commit", "origin/main"];
    assert_eq!(env.ok(&ws, "alice", &get), "two");
}

#[test]
fn show_of_a_remote_tracking_name_keeps_what_the_server_adds() {
    let (env, ws) = seeded_in(start_with_repo_and_accounts(&["alice"]));
    let renamed = env.run_stdin(
        &env.dir("home"),
        "alice",
        &["account", "rename", "alicia", "--yes", "--password-stdin"],
        "correct horse battery\n",
    );
    assert!(renamed.status.success(), "{renamed:?}");
    let show = |rev: &str| env.ok(&ws, "alicia", &["show", "--show-signature", rev]);
    let ids = env.ok(&ws, "alicia", &["log", "--format=%H", "HEAD"]);
    let by_name = show("origin/main");
    assert!(
        by_name.contains("Author: alicia (written as alice) <"),
        "{by_name}"
    );
    assert_eq!(by_name, show(ids.trim()));
}
