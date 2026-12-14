//! Linked work trees of a workspace of a pyn server: content from the server, pushes, locks by account and branches that
//! fetch and pull must leave alone.

use crate::common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{Env, REPO, start, start_with_repo_and_accounts};

fn clone(env: &Env, name: &str, extra: &[&str]) -> PathBuf {
    let ws = env.dir(name);
    let source = env.source(REPO);
    let mut args = vec!["clone"];
    args.extend(extra);
    args.extend([source.as_str(), ws.to_str().unwrap()]);
    env.ok(&env.dir("home"), "alice", &args);
    pyn_git::canonicalize(&ws).unwrap()
}

fn seeded(env: &Env) -> PathBuf {
    env.seed("alice", "Source/a.cpp", "one\n", None);
    env.seed("alice", "Content/m.umap", "map", None);
    clone(env, "ws", &["--local-store"])
}

fn read_only(path: &Path) -> bool {
    fs::metadata(path).unwrap().permissions().readonly()
}

#[test]
fn exclusive_files_are_read_only_in_each_tree_and_locks_go_by_account() {
    let env = start_with_repo_and_accounts(&["bob"]);
    let ws = seeded(&env);
    let wt = env.dir("wt");
    env.ok(
        &ws,
        "bob",
        &["worktree", "add", "-b", "bobs", wt.to_str().unwrap()],
    );
    let (mine, bobs) = (ws.join("Content/m.umap"), wt.join("Content/m.umap"));
    assert!(read_only(&mine) && read_only(&bobs));

    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    assert!(!read_only(&mine), "alice's lock frees her tree's file");
    assert!(read_only(&bobs), "and not the other tree's");
    let err = env.fails(&wt, "bob", &["lock", "Content/m.umap"]);
    assert!(err.contains("alice"), "{err}");
    assert!(read_only(&bobs));

    env.ok(&ws, "alice", &["unlock", "Content/m.umap"]);
    assert!(read_only(&mine));
    env.ok(&wt, "bob", &["lock", "Content/m.umap"]);
    assert!(
        !read_only(&bobs),
        "a lock in a linked tree frees that tree's file"
    );
    assert!(read_only(&mine));
    let err = env.fails(&ws, "alice", &["lock", "Content/m.umap"]);
    assert!(err.contains("bob"), "{err}");
    env.ok(&wt, "bob", &["unlock", "Content/m.umap"]);
    assert!(read_only(&bobs));
}

#[test]
fn a_linked_tree_pushes_and_fetch_pull_leave_its_branch_alone() {
    let env = start();
    let ws = seeded(&env);
    env.server_branch(&ws, "alice", "feature");
    env.ok(&ws, "alice", &["switch", "main"]);
    let wt = env.dir("wt");
    env.ok(
        &ws,
        "alice",
        &["worktree", "add", wt.to_str().unwrap(), "feature"],
    );

    fs::write(wt.join("Source/a.cpp"), "one\ntwo\n").unwrap();
    env.ok(&wt, "alice", &["add", "Source/a.cpp"]);
    env.ok(&wt, "alice", &["commit", "-m", "from the linked tree"]);
    env.ok(&wt, "alice", &["push"]);
    let other = clone(&env, "other", &["--local-store"]);
    env.ok(&other, "alice", &["switch", "feature"]);
    assert_eq!(
        fs::read_to_string(other.join("Source/a.cpp")).unwrap(),
        "one\ntwo\n"
    );

    // Somebody else moves the branch on the server; the tree that has it does not follow until it pulls.
    fs::write(other.join("Source/a.cpp"), "one\ntwo\nthree\n").unwrap();
    env.ok(&other, "alice", &["add", "Source/a.cpp"]);
    env.ok(&other, "alice", &["commit", "-m", "later"]);
    env.ok(&other, "alice", &["push"]);
    let before = env.ok(&wt, "alice", &["log", "--format=%H", "-n", "1"]);
    env.ok(&ws, "alice", &["fetch"]);
    env.ok(&ws, "alice", &["pull"]);
    assert_eq!(
        env.ok(&wt, "alice", &["log", "--format=%H", "-n", "1"]),
        before
    );
    assert_eq!(
        fs::read_to_string(wt.join("Source/a.cpp")).unwrap(),
        "one\ntwo\n"
    );
    assert_eq!(
        env.ok(&ws, "alice", &["branch", "--show-current"]).trim(),
        "main"
    );
    env.ok(&wt, "alice", &["pull"]);
    assert_eq!(
        fs::read_to_string(wt.join("Source/a.cpp")).unwrap(),
        "one\ntwo\nthree\n"
    );
    assert_eq!(
        fs::read_to_string(ws.join("Source/a.cpp")).unwrap(),
        "one\n",
        "the main tree is on its own branch"
    );
}

fn text(env: &Env, tree: &Path, args: &[&str]) -> String {
    env.ok(tree, "alice", args).trim().to_string()
}

/// What a tree's branch, files and record say; `status` lists nothing when the record matches the branch.
fn seen(env: &Env, tree: &Path) -> (String, String, String) {
    let status = text(env, tree, &["status", "--short"]);
    (
        text(env, tree, &["log", "--format=%H", "-n", "1"]),
        fs::read_to_string(tree.join("Source/a.cpp")).unwrap(),
        status,
    )
}

#[test]
fn fetch_pull_and_update_in_one_tree_leave_the_branch_of_another_alone() {
    let env = start();
    let ws = seeded(&env);
    env.server_branch(&ws, "alice", "feature");
    env.ok(&ws, "alice", &["switch", "main"]);
    let wt = env.dir("wt");
    env.ok(
        &ws,
        "alice",
        &["worktree", "add", wt.to_str().unwrap(), "feature"],
    );
    let other = clone(&env, "other", &["--local-store"]);
    for (branch, content) in [("main", "one\nmain\n"), ("feature", "one\nfeature\n")] {
        env.ok(&other, "alice", &["switch", branch]);
        fs::write(other.join("Source/a.cpp"), content).unwrap();
        env.ok(&other, "alice", &["add", "Source/a.cpp"]);
        env.ok(&other, "alice", &["commit", "-m", branch]);
        env.ok(&other, "alice", &["push"]);
    }

    let feature = seen(&env, &wt);
    assert!(feature.2.is_empty(), "{feature:?}");
    for command in [&["fetch"][..], &["pull"], &["update"]] {
        env.ok(&ws, "alice", command);
        assert_eq!(seen(&env, &wt), feature, "{command:?} in the other tree");
        assert_eq!(text(&env, &wt, &["branch", "--show-current"]), "feature");
    }
    let moved = seen(&env, &ws);
    assert_eq!(moved.1, "one\nmain\n");
    assert!(moved.2.is_empty(), "{moved:?}");

    // And the other way round.
    env.ok(&wt, "alice", &["pull"]);
    let pulled = seen(&env, &wt);
    assert_eq!(pulled.1, "one\nfeature\n");
    assert!(pulled.2.is_empty(), "{pulled:?}");
    assert_eq!(seen(&env, &ws), moved);
    for command in [&["update"][..], &["fetch"]] {
        env.ok(&wt, "alice", command);
        assert_eq!(seen(&env, &ws), moved, "{command:?} in the other tree");
    }
}

#[test]
fn content_the_store_lacks_comes_from_the_server_for_add() {
    let env = start();
    let ws = seeded(&env);
    env.seed("alice", "Source/c.cpp", "fresh\n", None);
    env.ok(&ws, "alice", &["fetch"]);
    let wt = env.dir("wt");
    env.ok(
        &ws,
        "alice",
        &[
            "worktree",
            "add",
            "-b",
            "next",
            wt.to_str().unwrap(),
            "origin/main",
        ],
    );
    assert_eq!(
        fs::read_to_string(wt.join("Source/c.cpp")).unwrap(),
        "fresh\n"
    );
    assert!(!ws.join("Source/c.cpp").exists());
}

#[test]
fn a_workspace_without_the_local_store_is_told_how_to_turn_it_on() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one\n", None);
    let plain = clone(&env, "plain", &["--no-local-store"]);
    let err = env.fails(&plain, "alice", &["worktree", "list"]);
    assert!(
        err.contains("local store") && err.contains("migrate"),
        "{err}"
    );
}
