//! Moving a workspace between commits where a path is a folder on one and a file on the other.

use crate::common;

use std::path::{Path, PathBuf};

use common::{Env, REPO, start};

fn clone(env: &Env, name: &str, store: &str) -> PathBuf {
    let ws = env.dir(name);
    env.ok(
        &env.dir("home"),
        "alice",
        &["clone", store, &env.source(REPO), ws.to_str().unwrap()],
    );
    pyn_git::canonicalize(&ws).unwrap()
}

/// `main` has `d/sub/x`; the published branch `flat`, checked out in the workspace, has the file `d` instead.
fn setup() -> (Env, PathBuf) {
    let env = start();
    env.seed("alice", "d/sub/x", "x\n", None);
    let ws = clone(&env, "ws", "--local-store");
    env.ok(&ws, "alice", &["switch", "-c", "flat"]);
    env.ok(&ws, "alice", &["rm", "d/sub/x"]);
    std::fs::write(ws.join("d"), "file\n").unwrap();
    env.ok(&ws, "alice", &["add", "d"]);
    env.ok(&ws, "alice", &["commit", "-m", "flatten"]);
    env.ok(&ws, "alice", &["push", "-u", "origin", "flat"]);
    (env, ws)
}

fn assert_folder(ws: &Path) {
    assert_eq!(std::fs::read_to_string(ws.join("d/sub/x")).unwrap(), "x\n");
}

fn assert_file(ws: &Path) {
    assert_eq!(std::fs::read_to_string(ws.join("d")).unwrap(), "file\n");
}

#[test]
fn switch_turns_a_file_into_a_folder_and_back() {
    let (env, ws) = setup();
    let plain = clone(&env, "plain", "--no-local-store");
    for (ws, from) in [(&ws, "flat"), (&plain, "main")] {
        env.ok(ws, "alice", &["switch", "main"]);
        assert_folder(ws);
        env.ok(ws, "alice", &["switch", "flat"]);
        assert_file(ws);
        env.ok(ws, "alice", &["switch", "main"]);
        assert_folder(ws);
        env.ok(ws, "alice", &["switch", from]);
    }
}

#[test]
fn an_untracked_file_in_the_folder_stops_the_switch() {
    let (env, ws) = setup();
    env.ok(&ws, "alice", &["switch", "main"]);
    std::fs::write(ws.join("d/sub/mine"), "mine\n").unwrap();
    for args in [&["switch", "flat"][..], &["switch", "--force", "flat"]] {
        let out = env.run(&ws, "alice", args);
        assert!(!out.status.success(), "{args:?}");
        assert_folder(&ws);
        assert!(ws.join("d/sub/mine").is_file(), "{args:?}");
    }
    assert_eq!(
        env.ok(&ws, "alice", &["branch", "--show-current"]),
        "main\n"
    );
}

#[test]
fn a_changed_file_in_the_way_needs_force() {
    let (env, ws) = setup();
    std::fs::write(ws.join("d"), "changed\n").unwrap();
    let out = env.run(&ws, "alice", &["switch", "main"]);
    assert!(!out.status.success());
    assert_eq!(std::fs::read_to_string(ws.join("d")).unwrap(), "changed\n");
    env.ok(&ws, "alice", &["switch", "--force", "main"]);
    assert_folder(&ws);
}

#[test]
fn cherry_pick_revert_and_reset_move_between_them() {
    let (env, ws) = setup();
    env.ok(&ws, "alice", &["switch", "main"]);
    env.ok(&ws, "alice", &["cherry-pick", "flat"]);
    assert_file(&ws);
    env.ok(&ws, "alice", &["reset", "--hard", "--yes", "HEAD~1"]);
    assert_folder(&ws);
    env.ok(&ws, "alice", &["cherry-pick", "flat"]);
    env.ok(&ws, "alice", &["revert", "--no-edit", "HEAD"]);
    assert_folder(&ws);
}

#[test]
fn update_and_pull_bring_the_change_both_ways() {
    let (env, ws) = setup();
    env.ok(&ws, "alice", &["switch", "main"]);
    let updated = clone(&env, "updated", "--no-local-store");
    let pulled = clone(&env, "pulled", "--local-store");
    env.ok(&ws, "alice", &["cherry-pick", "flat"]);
    env.ok(&ws, "alice", &["push"]);
    env.ok(&updated, "alice", &["update"]);
    assert_file(&updated);
    env.ok(&pulled, "alice", &["pull"]);
    assert_file(&pulled);
    env.ok(&ws, "alice", &["rm", "d"]);
    env.ok(&ws, "alice", &["commit", "-m", "drop"]);
    std::fs::create_dir_all(ws.join("d/sub")).unwrap();
    std::fs::write(ws.join("d/sub/x"), "x\n").unwrap();
    env.ok(&ws, "alice", &["add", "d/sub/x"]);
    env.ok(&ws, "alice", &["commit", "-m", "folder again"]);
    env.ok(&ws, "alice", &["push"]);
    env.ok(&updated, "alice", &["update"]);
    assert_folder(&updated);
    env.ok(&pulled, "alice", &["pull"]);
    assert_folder(&pulled);
}

#[test]
fn a_fast_forward_merge_turns_a_folder_into_a_file_and_back() {
    let (env, ws) = setup();
    let plain = clone(&env, "plain", "--no-local-store");
    env.ok(&plain, "alice", &["merge", "flat"]);
    assert_file(&plain);
    env.ok(&ws, "alice", &["rm", "d"]);
    env.ok(&ws, "alice", &["commit", "-m", "drop"]);
    std::fs::create_dir_all(ws.join("d/sub")).unwrap();
    std::fs::write(ws.join("d/sub/x"), "x\n").unwrap();
    env.ok(&ws, "alice", &["add", "d/sub/x"]);
    env.ok(&ws, "alice", &["commit", "-m", "folder again"]);
    env.ok(&ws, "alice", &["push"]);
    env.ok(&plain, "alice", &["merge", "flat"]);
    assert_folder(&plain);
}

#[test]
fn an_untracked_file_in_the_folder_stops_the_merge_before_the_branch_moves() {
    let (env, _) = setup();
    let plain = clone(&env, "plain", "--no-local-store");
    let head = env.ok(&plain, "alice", &["log", "--commits"]);
    std::fs::write(plain.join("d/sub/mine"), "mine\n").unwrap();
    let out = env.run(&plain, "alice", &["merge", "flat"]);
    assert_eq!(out.status.code(), Some(1));
    assert_folder(&plain);
    assert!(plain.join("d/sub/mine").is_file());
    assert_eq!(env.ok(&plain, "alice", &["log", "--commits"]), head);
}

#[test]
fn an_untracked_file_where_a_folder_goes_stops_the_merge_with_1() {
    let (env, ws) = setup();
    env.ok(&ws, "alice", &["switch", "main"]);
    env.ok(&ws, "alice", &["switch", "-c", "more"]);
    std::fs::create_dir_all(ws.join("e")).unwrap();
    std::fs::write(ws.join("e/y"), "y\n").unwrap();
    env.ok(&ws, "alice", &["add", "e/y"]);
    env.ok(&ws, "alice", &["commit", "-m", "more"]);
    env.ok(&ws, "alice", &["push", "-u", "origin", "more"]);
    let plain = clone(&env, "plain", "--no-local-store");
    std::fs::write(plain.join("e"), "mine\n").unwrap();
    let out = env.run(&plain, "alice", &["merge", "more"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(std::fs::read_to_string(plain.join("e")).unwrap(), "mine\n");
}

#[test]
fn commits_without_a_local_store_turn_a_folder_into_a_file_and_back() {
    let env = start();
    env.seed("alice", "d/sub/x", "x\n", None);
    let ws = clone(&env, "ws", "--no-local-store");
    env.ok(&ws, "alice", &["rm", "d/sub/x"]);
    std::fs::write(ws.join("d"), "file\n").unwrap();
    env.ok(&ws, "alice", &["add", "d"]);
    env.ok(&ws, "alice", &["commit", "-m", "flatten"]);
    assert_file(&clone(&env, "flat", "--no-local-store"));

    env.ok(&ws, "alice", &["rm", "d"]);
    std::fs::create_dir_all(ws.join("d/sub")).unwrap();
    std::fs::write(ws.join("d/sub/x"), "x\n").unwrap();
    env.ok(&ws, "alice", &["add", "d/sub/x"]);
    env.ok(&ws, "alice", &["commit", "-m", "folder again"]);
    assert_folder(&clone(&env, "nested", "--no-local-store"));
    assert_eq!(env.ok(&ws, "alice", &["verify"]), "");
}
