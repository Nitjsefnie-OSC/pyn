//! A commit in a workspace never publishes on its own unless the user opted out of local commits (decision #2213):
//! the path form of `pyn commit`, and workspaces that have no `local_store` setting yet.

use crate::common;

use std::path::{Path, PathBuf};

use common::{Env, REPO, start, start_empty};

fn clone_with(env: &Env, name: &str, extra: &[&str]) -> PathBuf {
    let ws = env.dir(name);
    let source = env.source(REPO);
    let mut args = vec!["clone"];
    args.extend(extra);
    args.extend([source.as_str(), ws.to_str().unwrap()]);
    env.ok(&env.dir("home"), "alice", &args);
    pyn_git::canonicalize(&ws).unwrap()
}

fn seeded() -> (Env, PathBuf) {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one", None);
    env.seed("alice", "Source/b.cpp", "bee", None);
    env.seed("alice", "Content/m.umap", "map", None);
    let ws = clone_with(&env, "ws", &[]);
    (env, ws)
}

/// What the server's default branch holds at `path`.
fn published(env: &Env, ws: &Path, path: &str) -> String {
    env.ok(ws, "alice", &["get", path])
}

fn config(ws: &Path) -> PathBuf {
    ws.join(".pyn/local_only/config.toml")
}

fn forget_setting(ws: &Path) {
    let text = std::fs::read_to_string(config(ws)).unwrap();
    let kept: String = text
        .lines()
        .filter(|l| !l.starts_with("local_store"))
        .map(|l| format!("{l}\n"))
        .collect();
    std::fs::write(config(ws), kept).unwrap();
    std::fs::remove_dir_all(ws.join(".pyn/local_only/store")).unwrap();
}

#[test]
fn a_path_commit_is_local_and_the_next_push_is_accepted() {
    let (env, ws) = seeded();
    std::fs::write(ws.join("Source/a.cpp"), "two").unwrap();
    env.ok(&ws, "alice", &["commit", "Source/a.cpp", "-m", "second"]);
    assert_eq!(published(&env, &ws, "Source/a.cpp"), "one");

    std::fs::write(ws.join("Source/new.cpp"), "new").unwrap();
    env.ok(&ws, "alice", &["add", "Source/new.cpp"]);
    env.ok(&ws, "alice", &["commit", "-m", "third"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(published(&env, &ws, "Source/a.cpp"), "two");
}

#[test]
fn a_path_commit_takes_only_the_named_paths() {
    let (env, ws) = seeded();
    std::fs::write(ws.join("Source/a.cpp"), "two").unwrap();
    std::fs::write(ws.join("Source/b.cpp"), "staged").unwrap();
    std::fs::write(ws.join("Source/c.cpp"), "new").unwrap();
    env.ok(&ws, "alice", &["add", "Source/b.cpp", "Source/c.cpp"]);
    env.ok(&ws, "alice", &["commit", "Source/a.cpp", "-m", "a only"]);
    let status = env.ok(&ws, "alice", &["status", "--porcelain"]);
    assert!(status.contains("M  Source/b.cpp"), "{status}");
    assert!(status.contains("A  Source/c.cpp"), "{status}");
    assert!(!status.contains("a.cpp"), "{status}");

    std::fs::write(ws.join("Source/c.cpp"), "newer").unwrap();
    env.ok(
        &ws,
        "alice",
        &["commit", "Source/c.cpp", "-m", "c as it is"],
    );
    assert_eq!(
        env.ok(&ws, "alice", &["get", "Source/c.cpp", "--commit", "HEAD"]),
        "newer"
    );
    std::fs::remove_file(ws.join("Source/a.cpp")).unwrap();
    env.ok(&ws, "alice", &["commit", "Source/a.cpp", "-m", "drop a"]);
    env.fails(&ws, "alice", &["get", "Source/a.cpp", "--commit", "HEAD"]);
    let status = env.ok(&ws, "alice", &["status", "--porcelain"]);
    assert!(status.contains("M  Source/b.cpp"), "{status}");
}

#[test]
fn a_refused_path_commit_changes_nothing() {
    let (env, ws) = seeded();
    std::fs::write(ws.join("Source/new.cpp"), "new").unwrap();
    let err = env.fails(&ws, "alice", &["commit", "Source/new.cpp", "-m", "x"]);
    assert!(err.contains("did not match"), "{err}");
    let err = env.fails(&ws, "alice", &["commit", "Source/a.cpp", "-m", "x"]);
    assert!(err.contains("nothing to commit"), "{err}");
    for flags in [&["--base", "1"][..], &["--file", "Source/new.cpp"]] {
        let mut args = vec!["commit", "Source/a.cpp", "-m", "x"];
        args.extend(flags);
        assert_eq!(env.run(&ws, "alice", &args).status.code(), Some(129));
    }
    let status = env.ok(&ws, "alice", &["status"]);
    assert!(status.contains("0 staged"), "{status}");
    assert_eq!(published(&env, &ws, "Source/a.cpp"), "one");
}

#[test]
fn an_exclusive_path_commits_locally_and_push_needs_the_lock() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["edit", "Content/m.umap"]);
    std::fs::write(ws.join("Content/m.umap"), "mine").unwrap();
    env.ok(&ws, "alice", &["commit", "Content/m.umap", "-m", "map"]);
    env.fails(&ws, "alice", &["push"]);
    assert_eq!(published(&env, &ws, "Content/m.umap"), "map");
}

#[test]
fn a_local_path_commit_takes_the_author_and_the_editor_like_the_staged_form() {
    let (env, ws) = seeded();
    std::fs::write(ws.join("Source/a.cpp"), "two").unwrap();
    let err = env.fails(&ws, "alice", &["commit", "Source/a.cpp"]);
    assert!(err.contains("PYN_EDITOR"), "{err}");
    let author = ["--author", "Ann <ann@example.com>"];
    env.ok(
        &ws,
        "alice",
        &[&["commit", "-m", "x", "Source/a.cpp"][..], &author].concat(),
    );
    let shown = env.ok(&ws, "alice", &["show", "HEAD"]);
    assert!(shown.contains("Ann <ann@example.com>"), "{shown}");
}

#[test]
fn amend_takes_the_named_paths() {
    let (env, ws) = seeded();
    std::fs::write(ws.join("Source/a.cpp"), "two").unwrap();
    env.ok(&ws, "alice", &["commit", "Source/a.cpp", "-m", "work"]);
    std::fs::write(ws.join("Source/b.cpp"), "also").unwrap();
    env.ok(
        &ws,
        "alice",
        &["commit", "--amend", "--no-edit", "Source/b.cpp"],
    );
    let shown = env.ok(&ws, "alice", &["show", "HEAD"]);
    assert!(
        shown.contains("a.cpp") && shown.contains("b.cpp") && shown.contains("work"),
        "{shown}"
    );
    // The VS Code extension tells whether amend works from this usage error.
    let probe = [
        "commit",
        "--amend",
        "--no-edit",
        "--",
        ".pyn/local_only/amend-probe",
    ];
    assert_eq!(env.run(&ws, "alice", &probe).status.code(), Some(129));
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(env.run(&ws, "alice", &probe).status.code(), Some(129));
}

#[test]
fn a_workspace_without_the_setting_keeps_local_commits() {
    let (env, ws) = seeded();
    forget_setting(&ws);
    std::fs::write(ws.join("Source/a.cpp"), "two").unwrap();
    env.ok(&ws, "alice", &["commit", "Source/a.cpp", "-m", "x"]);
    assert_eq!(published(&env, &ws, "Source/a.cpp"), "one");
    assert!(
        std::fs::read_to_string(config(&ws))
            .unwrap()
            .contains("local_store = \"true\"")
    );
}

#[test]
fn a_behind_workspace_without_the_setting_is_not_committed() {
    let (env, ws) = seeded();
    forget_setting(&ws);
    env.seed("bob", "Source/a.cpp", "theirs", Some(1));
    std::fs::write(ws.join("Source/a.cpp"), "mine").unwrap();
    for args in [
        &["commit", "Source/a.cpp", "-m", "x"][..],
        &["commit", "-a", "-m", "x"],
        &["push"],
    ] {
        let err = env.fails(&ws, "alice", args);
        assert!(err.contains("pyn update"), "{err}");
    }
    assert_eq!(published(&env, &ws, "Source/a.cpp"), "theirs");
    env.ok(&ws, "alice", &["status"]);
}

#[test]
fn opting_out_is_recorded_and_publishes_on_commit() {
    let (env, ws) = seeded();
    let plain = clone_with(&env, "plain", &["--no-local-store"]);
    assert!(
        std::fs::read_to_string(config(&plain))
            .unwrap()
            .contains("local_store = \"false\"")
    );
    std::fs::write(plain.join("Source/a.cpp"), "two").unwrap();
    env.ok(&plain, "alice", &["commit", "Source/a.cpp", "-m", "x"]);
    assert_eq!(published(&env, &ws, "Source/a.cpp"), "two");

    env.ok(
        &env.dir("home"),
        "alice",
        &["config", "set", "--global", "local_store", "false"],
    );
    forget_setting(&ws);
    env.ok(&ws, "alice", &["update"]);
    std::fs::write(ws.join("Source/b.cpp"), "direct").unwrap();
    env.ok(&ws, "alice", &["commit", "Source/b.cpp", "-m", "y"]);
    assert_eq!(published(&env, &ws, "Source/b.cpp"), "direct");
}

#[test]
fn an_initialised_folder_does_not_publish_on_commit() {
    let env = start_empty();
    let ws = env.dir("w");
    env.ok(
        &ws,
        "alice",
        &["--repo", "alice/fresh", "init", "--create-on-server"],
    );
    std::fs::write(ws.join("a.txt"), "one").unwrap();
    env.ok(&ws, "alice", &["add", "."]);
    env.ok(&ws, "alice", &["commit", "-m", "first"]);
    env.fails(&ws, "alice", &["get", "a.txt", "--rev", "1"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(env.ok(&ws, "alice", &["get", "a.txt", "--rev", "1"]), "one");
}

#[test]
fn the_first_commit_of_an_empty_repository_is_pushed() {
    let env = start_empty();
    let home = env.dir("home");
    env.ok(
        &home,
        "alice",
        &["repo", "create", "alice/empty", "--no-policy"],
    );
    let ws = env.dir("w");
    env.ok(
        &home,
        "alice",
        &["clone", &env.source("alice/empty"), ws.to_str().unwrap()],
    );
    std::fs::write(ws.join("a.txt"), "one").unwrap();
    env.ok(&ws, "alice", &["add", "."]);
    env.ok(&ws, "alice", &["commit", "-m", "first"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(env.ok(&ws, "alice", &["get", "a.txt", "--rev", "1"]), "one");
}

#[test]
fn a_commit_after_a_server_merge_can_be_pushed() {
    let (env, ws) = seeded();
    env.server_branch(&ws, "alice", "feature");
    std::fs::write(ws.join("Source/a.cpp"), "two").unwrap();
    env.ok(
        &ws,
        "alice",
        &["commit", "Source/a.cpp", "-m", "on feature"],
    );
    env.ok(&ws, "alice", &["push"]);
    env.ok(&ws, "alice", &["switch", "main"]);
    env.ok(&ws, "alice", &["merge", "feature"]);
    std::fs::write(ws.join("Source/b.cpp"), "after").unwrap();
    env.ok(
        &ws,
        "alice",
        &["commit", "Source/b.cpp", "-m", "after merge"],
    );
    env.ok(&ws, "alice", &["push"]);
}

/// Decision #2646: a shared file that was changed and changed back since the copy was taken is not stale.
#[test]
fn a_direct_commit_of_a_shared_file_is_judged_by_content() {
    let (env, _ws) = seeded();
    let plain = clone_with(&env, "plain", &["--no-local-store"]);
    env.seed("bob", "Source/a.cpp", "theirs", Some(1));
    env.seed("bob", "Source/a.cpp", "one", Some(2));

    // The clone recorded no base commit, as a workspace from an older pyn has none.
    std::fs::write(plain.join("Source/a.cpp"), "two").unwrap();
    env.ok(&plain, "alice", &["commit", "Source/a.cpp", "-m", "x"]);
    assert_eq!(published(&env, &plain, "Source/a.cpp"), "two");

    // This one names the commit just recorded, through the staged form.
    env.seed("bob", "Source/a.cpp", "theirs", Some(4));
    env.seed("bob", "Source/a.cpp", "two", Some(5));
    std::fs::write(plain.join("Source/a.cpp"), "three").unwrap();
    env.ok(&plain, "alice", &["add", "Source/a.cpp"]);
    env.ok(&plain, "alice", &["commit", "-m", "y"]);
    assert_eq!(published(&env, &plain, "Source/a.cpp"), "three");

    env.seed("bob", "Source/a.cpp", "theirs", Some(7));
    std::fs::write(plain.join("Source/a.cpp"), "mine").unwrap();
    let err = env.fails(&plain, "alice", &["commit", "Source/a.cpp", "-m", "z"]);
    assert!(err.contains("pyn update"), "{err}");
    assert_eq!(published(&env, &plain, "Source/a.cpp"), "theirs");
}
