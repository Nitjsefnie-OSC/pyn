//! A repository with a default branch other than `main`, driven through the CLI against an in-process server.

use crate::common;

use std::path::{Path, PathBuf};

use common::{Env, start_empty};

const NAME: &str = "alice/trunked";

fn create(env: &Env, extra: &[&str]) {
    let mut args = vec!["repo", "create", NAME, "--default-branch", "trunk"];
    args.extend(extra);
    env.ok(&env.dir("home"), "alice", &args);
}

fn clone(env: &Env, name: &str, flags: &[&str]) -> PathBuf {
    let ws = env.dir(name);
    let source = env.source(NAME);
    let mut args = vec!["clone"];
    args.extend(flags);
    args.extend([source.as_str(), ws.to_str().unwrap()]);
    env.ok(&env.dir("home"), "alice", &args);
    pyn_git::canonicalize(&ws).unwrap()
}

fn current(env: &Env, ws: &Path) -> String {
    env.ok(ws, "alice", &["branch", "--show-current"])
        .trim()
        .to_string()
}

#[test]
fn clones_follow_the_default_branch_and_stay_where_they_are_when_it_changes() {
    let env = start_empty();
    create(&env, &[]);
    let home = env.dir("home");
    let shown = env.ok(&home, "alice", &["repo", "show", NAME]);
    assert!(shown.contains("default      trunk"), "{shown}");

    for (name, flags) in [("plain", &["--no-local-store"][..]), ("stored", &[])] {
        let ws = clone(&env, name, flags);
        assert_eq!(current(&env, &ws), "trunk", "{name}");
        let status = env.ok(&ws, "alice", &["status"]);
        assert!(status.starts_with("On branch trunk"), "{name}: {status}");
    }
    let plain = env.dir("plain");
    std::fs::write(plain.join("notes.txt"), "one\n").unwrap();
    env.ok(&plain, "alice", &["add", "notes.txt"]);
    env.ok(&plain, "alice", &["commit", "-m", "notes"]);
    let stored = env.dir("stored");
    env.ok(&stored, "alice", &["pull"]);
    std::fs::write(stored.join("more.txt"), "two\n").unwrap();
    env.ok(&stored, "alice", &["add", "more.txt"]);
    env.ok(&stored, "alice", &["commit", "-m", "more"]);
    env.ok(&stored, "alice", &["push"]);
    let err = env.fails(&plain, "alice", &["pr", "create", "--title", "x"]);
    assert!(err.contains("on the default branch"), "{err}");

    env.ok(&plain, "alice", &["branch", "develop"]);
    env.ok(
        &home,
        "alice",
        &["repo", "edit", NAME, "--default-branch", "develop"],
    );
    assert_eq!(current(&env, &plain), "trunk");
    assert_eq!(current(&env, &env.dir("stored")), "trunk");
    let later = clone(&env, "later", &["--no-local-store"]);
    assert_eq!(current(&env, &later), "develop");

    env.ok(&later, "alice", &["branch", "-d", "trunk"]);
    let err = env.fails(&later, "alice", &["branch", "-d", "develop"]);
    assert!(err.contains("this workspace is on it"), "{err}");
    let outside = env.ok(&home, "alice", &["--repo", NAME, "branch"]);
    assert_eq!(outside, "* develop\n");
}

#[test]
fn a_workspace_that_holds_nothing_takes_the_repositorys_default_branch() {
    let env = start_empty();
    create(&env, &[]);
    let ws = env.dir("fresh");
    env.ok(&ws, "alice", &["--repo", NAME, "init"]);
    env.ok(&ws, "alice", &["config", "set", "repo", NAME]);
    env.ok(&ws, "alice", &["update"]);
    assert_eq!(current(&env, &ws), "trunk");
    assert!(ws.join(".pyn/pyn.toml").exists());
}

#[test]
fn a_default_branch_that_would_change_the_policy_is_refused() {
    let env = start_empty();
    create(&env, &[]);
    let ws = clone(&env, "ws", &["--no-local-store"]);
    env.ok(&ws, "alice", &["branch", "behind"]);
    let policy = ws.join(".pyn/pyn.toml");
    env.ok(&ws, "alice", &["lock", ".pyn/pyn.toml"]);
    std::fs::write(&policy, "[meta]\ndefault = \"shared\"\n").unwrap();
    env.ok(
        &ws,
        "alice",
        &["commit", ".pyn/pyn.toml", "-m", "all shared"],
    );
    let err = env.fails(
        &ws,
        "alice",
        &["repo", "edit", NAME, "--default-branch", "behind"],
    );
    assert!(err.contains("default_branch_policy_differs"), "{err}");
}

#[test]
fn another_repository_named_for_one_run_is_read_at_its_own_default_branch() {
    let env = start_empty();
    create(&env, &[]);
    let home = env.dir("home");
    env.ok(&home, "alice", &["repo", "create", "alice/other"]);
    let ws = clone(&env, "ws", &["--no-local-store"]);
    env.ok(&ws, "alice", &["switch", "-c", "feature"]);

    let other = ["--repo", "alice/other"];
    let listed = env.ok(&ws, "alice", &[&other[..], &["branch"]].concat());
    assert_eq!(listed, "* main\n");
    env.ok(&ws, "alice", &[&other[..], &["files"]].concat());
    env.ok(&ws, "alice", &[&other[..], &["branch", "side"]].concat());
    env.ok(
        &ws,
        "alice",
        &[&other[..], &["branch", "-m", "side", "feature"]].concat(),
    );
    env.ok(
        &ws,
        "alice",
        &[&other[..], &["branch", "-d", "feature"]].concat(),
    );
    assert_eq!(current(&env, &ws), "feature");

    let same = env.ok(&ws, "alice", &["--repo", "Alice/Trunked", "branch"]);
    assert!(same.contains("* feature\n"), "{same}");
}
