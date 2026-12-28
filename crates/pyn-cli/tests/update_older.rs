//! `pyn update` in a workspace with a local store brings shared files only from a commit that contains every server
//! commit `HEAD` builds on (decision #2667).

use std::path::{Path, PathBuf};

use crate::common::{self, Env, REPO, start, start_without_shared_numbers};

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
    seeded_on(start())
}

fn seeded_on(env: Env) -> (Env, PathBuf, String) {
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

/// An old copy of `MAP`, edited, taken while the path was exclusive.
fn old_map_edited() -> (Env, PathBuf) {
    let (env, ws, _) = seeded();
    let first = head(&env, &ws);
    env.ok(&ws, "alice", &["lock", MAP]);
    commit(&env, &ws, MAP, "map two");
    env.ok(&ws, "alice", &["push"]);
    env.ok(&ws, "alice", &["update", "--revision", &first, MAP]);
    write(&ws, MAP, "mine");
    (env, ws)
}

/// Commits everything, which must be refused for `MAP`, and leaves the server's copy alone.
fn old_map_stays_out(env: &Env, ws: &Path) {
    let err = env.fails(ws, "alice", &["commit", "-a", "-m", "mine"]);
    assert!(err.contains(MAP), "{err}");
    env.ok(ws, "alice", &["push"]);
    assert_eq!(read(&clone(env, "check", &[]), MAP), "map two");
}

#[test]
fn an_old_exclusive_copy_is_still_refused_after_pushing_the_policy_that_shares_it() {
    let (env, ws) = old_map_edited();
    commit(&env, &ws, ".pyn/pyn.toml", "[meta]\ndefault = \"shared\"\n");
    env.ok(&ws, "alice", &["push"]);
    old_map_stays_out(&env, &ws);
}

#[test]
fn an_old_exclusive_copy_is_still_refused_after_a_push_following_anothers_policy_change() {
    let (env, ws) = old_map_edited();
    let other = clone(&env, "other", &[]);
    let shared = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Art/\"]\n";
    commit(&env, &other, ".pyn/pyn.toml", shared);
    env.ok(&other, "alice", &["push"]);
    // Pushing an exclusive file anywhere takes every record's mode from the server.
    env.server_branch(&ws, "alice", "side");
    std::fs::create_dir(ws.join("Art")).unwrap();
    env.ok(&ws, "alice", &["lock", "Art/x.png"]);
    commit(&env, &ws, "Art/x.png", "art\n");
    env.ok(&ws, "alice", &["push"]);
    env.ok(&ws, "alice", &["switch", "main"]);
    env.ok(&ws, "alice", &["fetch"]);
    env.ok(&ws, "alice", &["reset", "--soft", "origin/main"]);
    old_map_stays_out(&env, &ws);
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
    let err = env.fails(&ws, "alice", &["push"]);
    assert!(err.contains("non-fast-forward"), "{err}");
    assert_eq!(read(&clone(&env, "check", &[]), MAP), "map two");
}

/// Once `HEAD` has the change that made the path shared, the copy is brought up to date with `checkout`.
#[test]
fn an_old_exclusive_record_of_a_shared_file_is_refused_until_checked_out() {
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
    env.ok(&ws, "alice", &["fetch"]);
    env.ok(&ws, "alice", &["reset", "--soft", "origin/main"]);

    let err = env.fails(&ws, "alice", &["commit", "-a", "-m", "mine"]);
    let way = format!("pyn checkout HEAD -- {MAP}");
    assert!(err.contains(&way), "{err}");
    env.ok(&ws, "alice", &["checkout", "--yes", "HEAD", "--", MAP]);
    assert_eq!(read(&ws, MAP), "map two");
    write(&ws, MAP, "mine again");
    env.ok(&ws, "alice", &["commit", "-a", "-m", "mine"]);
}

/// Rewrites the record of files as v0.4.7 wrote it: version 2, a number on every file, no `exclusive_hash`.
fn as_v047(ws: &Path) {
    let path = ws.join(".pyn/local_only/state/files.toml");
    let text = std::fs::read_to_string(&path).unwrap();
    let old: String = text
        .lines()
        .filter(|l| !l.starts_with("exclusive_hash"))
        .map(|l| match l {
            "version = 3" => "version = 2\n".to_string(),
            l => format!("{l}\n"),
        })
        .collect();
    assert!(old.contains("version = 2"), "{text}");
    std::fs::write(path, old).unwrap();
}

#[test]
fn an_old_exclusive_copy_recorded_as_shared_by_an_older_release_is_still_refused() {
    let (env, ws) = old_map_edited();
    commit(&env, &ws, ".pyn/pyn.toml", "[meta]\ndefault = \"shared\"\n");
    env.ok(&ws, "alice", &["push"]);
    as_v047(&ws);
    old_map_stays_out(&env, &ws);
}

#[test]
fn an_upgraded_record_of_a_shared_file_commits_as_before() {
    let (env, ws, _) = seeded_on(start_without_shared_numbers());
    env.seed("alice", A, "newer\n", Some(2));
    // A record ahead of `HEAD`, as an older release's `update` could leave one.
    let newer = clone(&env, "newer", &[]);
    for file in [A, ".pyn/local_only/state/files.toml"] {
        std::fs::copy(newer.join(file), ws.join(file)).unwrap();
    }
    as_v047(&ws);
    write(&ws, A, "mine\n");
    env.ok(&ws, "alice", &["commit", "-a", "-m", "mine"]);
    as_v047(&ws);
    write(&ws, A, "on the tip\n");
    env.ok(&ws, "alice", &["commit", "-a", "-m", "on the tip"]);
}

#[test]
fn a_number_that_names_no_commit_is_a_revision_of_an_exclusive_file() {
    let (env, _, _) = seeded();
    env.seed("alice", "Content/new.umap", "one", None);
    let ws = clone(&env, "bare", &["--no-local-store"]);
    env.ok(&ws, "alice", &["lock", MAP]);
    commit(&env, &ws, MAP, "map two");
    env.ok(&ws, "alice", &["lock", MAP]);
    env.ok(
        &ws,
        "alice",
        &["restore", "--yes", "--source", "0000001", MAP],
    );
    assert_eq!(read(&ws, MAP), "map");
    let stored = clone(&env, "stored", &[]);
    env.ok(&stored, "alice", &["lock", MAP]);
    env.ok(
        &stored,
        "alice",
        &["restore", "--yes", "--source", "0000002", MAP],
    );
    assert_eq!(read(&stored, MAP), "map two");
}

/// The server's newer revisions of a shared file that hold the same content again are nothing to bring.
#[test]
fn a_shared_file_changed_and_changed_back_is_not_behind() {
    let (env, ws, _) = seeded();
    env.seed("alice", A, "other\n", Some(2));
    env.seed("alice", A, "new\n", Some(3));
    let out = env.ok(&ws, "alice", &["status"]);
    assert!(!out.contains("behind"), "{out}");
}

#[cfg(unix)]
#[test]
fn a_mode_change_under_a_local_commit_is_behind() {
    use std::os::unix::fs::PermissionsExt;
    let (env, ws, _) = seeded();
    let other = clone(&env, "other", &[]);
    commit(&env, &ws, A, "mine\n");
    std::fs::set_permissions(other.join(A), std::fs::Permissions::from_mode(0o755)).unwrap();
    env.ok(&other, "alice", &["add", A]);
    env.ok(&other, "alice", &["commit", "-m", "executable"]);
    env.ok(&other, "alice", &["push"]);
    let out = env.ok(&ws, "alice", &["status"]);
    assert!(out.contains("behind"), "{out}");
}

#[test]
fn restore_takes_a_commit_for_a_shared_file() {
    let (env, ws, first) = seeded();
    env.ok(&ws, "alice", &["restore", "--source", &first, A]);
    assert_eq!(read(&ws, A), "old\n");
    let out = env.ok(&ws, "alice", &["status", "--short"]);
    assert_eq!(out.lines().collect::<Vec<_>>(), [format!(" M {A}")]);

    env.ok(&ws, "alice", &["restore", "--yes", "--source", "HEAD", A]);
    env.ok(
        &ws,
        "alice",
        &["restore", "--source", &first, "--staged", A],
    );
    assert_eq!(read(&ws, A), "new\n");
    env.ok(&ws, "alice", &["commit", "-m", "back"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(read(&clone(&env, "check", &[]), A), "old\n");

    let bare = clone(&env, "bare", &["--no-local-store"]);
    env.ok(&bare, "alice", &["restore", "--source", "HEAD~1", A]);
    assert_eq!(read(&bare, A), "new\n");
    let err = env.fails(&ws, "alice", &["restore", "--source", "r1", A]);
    assert!(err.contains("not_exclusive"), "{err}");
}

const LATER: &str = "Source/sub/later.cpp";

/// As [`seeded`], with a file the first commit lacks.
fn with_later() -> (Env, PathBuf, String) {
    let (env, ws, first) = seeded();
    env.seed("alice", LATER, "later\n", None);
    env.ok(&ws, "alice", &["pull"]);
    (env, ws, first)
}

fn short_status(env: &Env, ws: &Path) -> Vec<String> {
    let out = env.ok(ws, "alice", &["status", "--short"]);
    out.lines().map(str::to_string).collect()
}

/// Recorded from git 2.43: `restore --source` of a tracked path the source lacks removes it from what it restores,
/// leaving `" D"`, with `--staged` `"D "` and the file untracked, with both `"D "`; other paths are unmatched.
#[test]
fn restore_from_a_commit_without_the_file_removes_it() {
    let (env, ws, first) = with_later();
    let restore = |extra: &[&str]| {
        let mut args = vec!["restore", "--source", &first];
        args.extend(extra);
        env.ok(&ws, "alice", &args);
    };
    let back = || {
        env.ok(&ws, "alice", &["restore", "--staged", LATER]);
        env.ok(
            &ws,
            "alice",
            &["restore", "--yes", "--source", "HEAD", LATER],
        );
    };
    restore(&[LATER]);
    assert!(!ws.join("Source/sub").exists());
    assert_eq!(short_status(&env, &ws), [format!(" D {LATER}")]);
    back();
    restore(&["--staged", LATER]);
    assert_eq!(read(&ws, LATER), "later\n");
    let status = short_status(&env, &ws);
    assert_eq!(status[0], format!("D  {LATER}"), "{status:?}");
    back();
    restore(&["--staged", "--worktree", LATER]);
    assert!(!ws.join(LATER).exists());
    assert_eq!(short_status(&env, &ws), [format!("D  {LATER}")]);
    // Staged for deletion, it is no longer a tracked path.
    env.fails(&ws, "alice", &["restore", "--source", &first, LATER]);
    back();

    write(&ws, LATER, "mine\n");
    env.fails(&ws, "alice", &["restore", "--source", &first, LATER]);
    assert_eq!(read(&ws, LATER), "mine\n");
    restore(&["--yes", LATER]);
    assert!(!ws.join(LATER).exists());

    write(&ws, "Source/untracked.cpp", "u\n");
    for path in ["Source/untracked.cpp", "Source/nosuch.cpp"] {
        env.fails(&ws, "alice", &["restore", "--source", &first, path]);
    }
    assert_eq!(read(&ws, "Source/untracked.cpp"), "u\n");

    write(&ws, "Source/new.cpp", "n\n");
    env.ok(&ws, "alice", &["add", "Source/new.cpp"]);
    restore(&["--yes", "Source/new.cpp"]);
    assert!(!ws.join("Source/new.cpp").exists());
    let status = short_status(&env, &ws);
    assert!(
        status.contains(&"AD Source/new.cpp".to_string()),
        "{status:?}"
    );
}

#[cfg(unix)]
#[test]
fn restore_removes_nothing_through_a_link() {
    let (env, ws, first) = with_later();
    let outside = env.dir("outside");
    std::fs::write(outside.join("later.cpp"), "later\n").unwrap();
    std::fs::remove_dir_all(ws.join("Source/sub")).unwrap();
    std::os::unix::fs::symlink(&outside, ws.join("Source/sub")).unwrap();
    env.run(
        &ws,
        "alice",
        &["restore", "--yes", "--source", &first, LATER],
    );
    assert_eq!(read(&outside, "later.cpp"), "later\n");
}

#[test]
fn restoring_an_exclusive_file_from_before_it_existed_takes_the_lock_to_delete_it() {
    let (env, _, first) = seeded();
    const NEW: &str = "Content/new.umap";
    env.seed("alice", NEW, "new map", None);
    let ws = clone(&env, "bare", &["--no-local-store"]);
    let args = ["restore", "--yes", "--source", &first, NEW];
    let err = env.fails(&ws, "alice", &args);
    assert!(err.contains("lock"), "{err}");
    env.ok(&ws, "alice", &["lock", NEW]);
    env.fails(&ws, "alice", &["restore", "--source", &first, NEW]);
    env.ok(&ws, "alice", &args);
    assert!(!ws.join(NEW).exists());
    assert!(!clone(&env, "check", &[]).join(NEW).exists());
}
