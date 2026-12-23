//! `pyn update` in a workspace with a local store brings shared files only from a commit that contains every server
//! commit `HEAD` builds on (decision #2667).

use std::path::{Path, PathBuf};

use crate::common::{self, Env, REPO, start};

const A: &str = "Source/a.cpp";
const MAP: &str = "Content/m.umap";

fn clone(env: &Env, name: &str, extra: &[&str]) -> PathBuf {
    let ws = env.dir(name);
    let source = env.source(REPO);
    let mut args = vec!["clone"];
    args.extend(extra);
    args.extend([source.as_str(), ws.to_str().unwrap()]);
    env.ok(&env.dir("home"), "alice", &args);
    pyn_git::canonicalize(&ws).unwrap()
}

/// `a.cpp` at "old" then "new", with a map; the id of the "old" commit.
fn seeded() -> (Env, PathBuf, String) {
    let env = start();
    env.seed("alice", A, "old\n", None);
    env.seed("alice", MAP, "map", None);
    let first = head(&env, &clone(&env, "first", &[]));
    env.seed("alice", A, "new\n", Some(1));
    let ws = clone(&env, "ws", &[]);
    (env, ws, first)
}

fn head(env: &Env, ws: &Path) -> String {
    let log = env.ok(ws, "alice", &["log", "--commits", "--limit", "1"]);
    common::cell_rows(&log).pop().unwrap()[0].clone()
}

fn read(ws: &Path, path: &str) -> String {
    std::fs::read_to_string(ws.join(path)).unwrap()
}

fn write(ws: &Path, path: &str, text: &str) {
    let target = ws.join(path);
    if target.exists() {
        common::make_writable(&target);
    }
    std::fs::write(target, text).unwrap();
}

fn commit(env: &Env, ws: &Path, path: &str, text: &str) {
    write(ws, path, text);
    env.ok(ws, "alice", &["add", path]);
    env.ok(ws, "alice", &["commit", "-m", text.trim()]);
}

/// Runs `args`, which must be refused for an older source and change nothing.
fn refused(env: &Env, ws: &Path, args: &[&str]) -> String {
    let before = (read(ws, A), env.ok(ws, "alice", &["status"]));
    let out = env.run(ws, "alice", args);
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    let out_text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{args:?}: {out_text}{err}");
    assert!(err.contains("lacks commits"), "{err}");
    assert_eq!(before, (read(ws, A), env.ok(ws, "alice", &["status"])));
    err
}

/// Runs every command the refusal offers.
fn run_offered(env: &Env, ws: &Path, err: &str) {
    let offered: Vec<&str> = err
        .lines()
        .filter_map(|l| l.strip_prefix("\tpyn "))
        .collect();
    assert!(!offered.is_empty(), "{err}");
    for command in offered {
        env.ok(ws, "alice", &command.split(' ').collect::<Vec<_>>());
    }
}

#[test]
fn an_older_commit_is_refused_and_the_offered_commands_roll_back() {
    let (env, ws, first) = seeded();
    env.seed("alice", "Source/later.cpp", "later", None);
    env.ok(&ws, "alice", &["pull"]);

    let err = refused(&env, &ws, &["update", "--revision", &first]);
    assert!(err.contains(A) && err.contains("Source/later.cpp"), "{err}");
    run_offered(&env, &ws, &err);
    assert_eq!(read(&ws, A), "old\n");
    assert!(!ws.join("Source/later.cpp").exists());
    env.ok(&ws, "alice", &["commit", "-a", "-m", "roll back"]);
    env.ok(&ws, "alice", &["push"]);
    let other = clone(&env, "other", &[]);
    assert_eq!(read(&other, A), "old\n");
    assert!(!other.join("Source/later.cpp").exists());
}

#[test]
fn a_newer_commit_is_brought() {
    let (env, ws, _) = seeded();
    env.seed("alice", A, "newer\n", Some(2));
    let newer = head(&env, &clone(&env, "other", &[]));
    env.ok(&ws, "alice", &["update", "--revision", &newer]);
    assert_eq!(read(&ws, A), "newer\n");
}

/// The tip of a deleted branch, which no fetch brings, is judged by the history the server has for it.
#[test]
fn a_commit_that_no_branch_reaches_is_judged_by_its_history() {
    let (env, ws, first) = seeded();
    env.server_branch(&ws, "alice", "gone");
    commit(&env, &ws, A, "gone\n");
    env.ok(&ws, "alice", &["push"]);
    let tip = head(&env, &ws);
    env.ok(&ws, "alice", &["switch", "main"]);
    env.ok(&ws, "alice", &["branch", "-D", "gone"]);
    env.ok(&env.dir("seed"), "alice", &["branch", "-D", "gone"]);

    let fresh = clone(&env, "fresh", &[]);
    env.ok(&fresh, "alice", &["update", "--revision", &tip]);
    assert_eq!(read(&fresh, A), "gone\n");

    // Once main has moved on, only the commit it lacks is named.
    env.seed("alice", "Source/later.cpp", "later", None);
    let late = clone(&env, "late", &[]);
    let err = refused(&env, &late, &["update", "--revision", &tip]);
    assert!(err.contains("Source/later.cpp"), "{err}");
    assert!(!err.contains(&first[..7]), "{err}");
    run_offered(&env, &late, &err);
    assert!(!late.join("Source/later.cpp").exists());
}

#[test]
fn unpushed_commits_do_not_let_an_older_commit_in() {
    let (env, ws, first) = seeded();
    commit(&env, &ws, "Source/mine.cpp", "mine\n");
    refused(&env, &ws, &["update", "--revision", &first]);
    env.seed("alice", A, "newer\n", Some(2));
    env.ok(&ws, "alice", &["update"]);
    assert_eq!(read(&ws, A), "newer\n");
}

/// A store workspace on `feature`, which has merged `main`'s newer `a.cpp` without pushing it.
fn merged_main() -> (Env, PathBuf) {
    let (env, ws, _) = seeded();
    env.server_branch(&ws, "alice", "feature");
    commit(&env, &ws, "Source/side.cpp", "side\n");
    env.ok(&ws, "alice", &["push"]);
    env.seed("alice", A, "main\n", Some(2));
    env.ok(&ws, "alice", &["fetch"]);
    env.ok(&ws, "alice", &["merge", "origin/main"]);
    (env, ws)
}

#[test]
fn a_plain_update_ahead_of_its_upstream_brings_nothing_older() {
    let (env, ws) = merged_main();
    env.ok(&ws, "alice", &["update"]);
    assert_eq!(read(&ws, A), "main\n");

    // With something to bring from the upstream, which still lacks the merged commit.
    let other = clone(&env, "other", &[]);
    env.ok(&other, "alice", &["switch", "feature"]);
    commit(&env, &other, "Source/theirs.cpp", "theirs\n");
    env.ok(&other, "alice", &["push"]);
    let err = refused(&env, &ws, &["update"]);
    assert!(err.contains("Source/theirs.cpp"), "{err}");
    assert!(err.contains("`pyn pull`"), "{err}");
    env.ok(&ws, "alice", &["pull"]);
    assert_eq!(read(&ws, "Source/theirs.cpp"), "theirs\n");
    assert_eq!(read(&ws, A), "main\n");
}

#[test]
fn a_commit_that_joins_two_server_lines_needs_both_in_the_source() {
    let (env, ws) = merged_main();
    env.ok(&ws, "alice", &["switch", "main"]);
    env.ok(&ws, "alice", &["pull"]);
    let main = head(&env, &ws);
    env.ok(&ws, "alice", &["switch", "feature"]);

    // The newer of the two lines alone lacks the other one.
    let err = refused(&env, &ws, &["update", "--revision", &main]);
    assert!(err.contains("Source/side.cpp"), "{err}");
    run_offered(&env, &ws, &err);
    assert!(!ws.join("Source/side.cpp").exists());
}

#[cfg(unix)]
#[test]
fn a_commit_that_only_changes_a_mode_counts() {
    let (env, ws, _) = seeded();
    let before = head(&env, &ws);
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(ws.join(A), std::fs::Permissions::from_mode(0o755)).unwrap();
    env.ok(&ws, "alice", &["add", A]);
    env.ok(&ws, "alice", &["commit", "-m", "executable"]);
    env.ok(&ws, "alice", &["push"]);
    refused(&env, &ws, &["update", "--revision", &before]);
}

#[test]
fn a_shared_file_that_was_exclusive_at_the_source_is_refused_too() {
    let (env, ws, _) = seeded();
    let first = head(&env, &ws);
    env.ok(&ws, "alice", &["lock", MAP]);
    commit(&env, &ws, MAP, "map two");
    commit(&env, &ws, ".pyn/pyn.toml", "[meta]\ndefault = \"shared\"\n");
    env.ok(&ws, "alice", &["push"]);
    env.ok(&ws, "alice", &["update"]);

    let err = refused(&env, &ws, &["update", "--revision", &first, MAP]);
    assert!(err.contains(MAP), "{err}");
}

#[test]
fn an_exclusive_file_may_still_go_back() {
    let (env, ws, _) = seeded();
    let first = head(&env, &ws);
    env.ok(&ws, "alice", &["lock", MAP]);
    commit(&env, &ws, MAP, "map two");
    env.ok(&ws, "alice", &["push"]);
    env.ok(&ws, "alice", &["update", "--revision", &first, MAP]);
    assert_eq!(read(&ws, MAP), "map");
}

#[test]
fn without_a_local_store_an_older_commit_is_brought() {
    let (env, _, first) = seeded();
    let ws = clone(&env, "bare", &["--no-local-store"]);
    env.ok(&ws, "alice", &["update", "--revision", &first]);
    assert_eq!(read(&ws, A), "old\n");
}

/// A newer copy whose content an older commit of the branch had too, as after a revert on the server.
fn reverted_on_server() -> (Env, PathBuf) {
    let (env, ws, _) = seeded();
    env.seed("alice", A, "old\n", Some(2));
    env.ok(&ws, "alice", &["update", A]);
    assert_eq!(read(&ws, A), "old\n");
    (env, ws)
}

#[test]
fn stash_keeps_a_newer_copy_and_puts_the_edit_back_on_it() {
    let (env, ws) = reverted_on_server();
    write(&ws, A, "mine\n");
    env.ok(&ws, "alice", &["stash"]);
    assert_eq!(read(&ws, A), "old\n");
    env.ok(&ws, "alice", &["stash", "pop"]);
    assert_eq!(read(&ws, A), "mine\n");
}

#[test]
fn switch_and_reset_carry_a_newer_copy() {
    let (env, ws) = reverted_on_server();
    env.ok(&ws, "alice", &["switch", "-c", "side"]);
    assert_eq!(read(&ws, A), "old\n");
    env.ok(&ws, "alice", &["switch", "main"]);
    env.ok(&ws, "alice", &["reset"]);
    assert_eq!(read(&ws, A), "old\n");
    write(&ws, A, "mine\n");
    env.ok(&ws, "alice", &["stash"]);
    assert_eq!(read(&ws, A), "old\n");
}

#[test]
fn a_file_deleted_in_head_is_not_brought_back() {
    let (env, ws, first) = seeded();
    env.ok(&ws, "alice", &["rm", A]);
    env.ok(&ws, "alice", &["commit", "-m", "drop a"]);
    env.ok(&ws, "alice", &["push"]);
    let out = env.run(&ws, "alice", &["update", "--revision", &first]);
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(!ws.join(A).exists());
    run_offered(&env, &ws, &err);
    assert_eq!(read(&ws, A), "old\n");
}

/// A copy taken at an older revision while the path was exclusive does not replace the newer one once it is shared.
#[test]
fn an_old_copy_taken_while_exclusive_is_not_committed_over_the_newer_one() {
    let (env, ws, _) = seeded();
    let first = head(&env, &ws);
    env.ok(&ws, "alice", &["lock", MAP]);
    commit(&env, &ws, MAP, "map two");
    env.ok(&ws, "alice", &["push"]);
    env.ok(&ws, "alice", &["update", "--revision", &first, MAP]);
    write(&ws, MAP, "mine");
    let other = clone(&env, "other", &[]);
    commit(
        &env,
        &other,
        ".pyn/pyn.toml",
        "[meta]\ndefault = \"shared\"\n",
    );
    env.ok(&other, "alice", &["push"]);
    env.fails(&ws, "alice", &["update"]);
    let err = env.fails(&ws, "alice", &["commit", "-a", "-m", "mine"]);
    assert!(err.contains(MAP), "{err}");
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(read(&clone(&env, "check", &[]), MAP), "map two");
}
