//! A rename of only the case works as in git, whether or not the disk ignores case (#2584).

use crate::common::{self, Env, REPO, start};

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn clone(env: &Env, name: &str, user: &str) -> PathBuf {
    let ws = env.dir(name);
    let source = env.source(REPO);
    env.ok(
        &env.dir("home"),
        user,
        &["clone", source.as_str(), ws.to_str().unwrap()],
    );
    ws
}

fn write(ws: &Path, path: &str, text: &str) {
    let target = ws.join(path);
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    if target.exists() {
        common::make_writable(&target);
    }
    std::fs::write(target, text).unwrap();
}

fn status(env: &Env, ws: &Path) -> Vec<String> {
    let out = env.ok(ws, "alice", &["status", "--porcelain"]);
    out.lines().map(str::to_string).collect()
}

/// Whether the disk ignores case, found as the workspace probes it. Where it does not, the two names are two files and the
/// other tests have nothing to say.
fn ignores_case(ws: &Path) -> bool {
    let probe = ws.join("Case-Probe");
    std::fs::write(&probe, "").unwrap();
    let folds = ws.join("case-probe").exists();
    std::fs::remove_file(probe).unwrap();
    folds
}

/// The names in the folder, as the disk spells them.
fn names(ws: &Path) -> Vec<String> {
    let mut found: Vec<_> = std::fs::read_dir(ws)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n != ".pyn")
        .collect();
    found.sort();
    found
}

#[test]
fn mv_renames_to_the_same_name_in_another_case_and_status_shows_it_once() {
    let env = start();
    env.seed("alice", "Arena.txt", "one", None);
    let ws = clone(&env, "ws", "alice");
    env.ok(&ws, "alice", &["mv", "Arena.txt", "arena.txt"]);
    assert_eq!(
        std::fs::read_to_string(ws.join("arena.txt")).unwrap(),
        "one"
    );
    assert_eq!(status(&env, &ws), ["R  Arena.txt -> arena.txt"]);
    env.ok(&ws, "alice", &["commit", "-m", "case"]);
    assert!(status(&env, &ws).is_empty());
}

#[test]
fn a_pull_merges_a_server_rename_of_the_case_with_a_local_edit() {
    let env = start();
    env.seed("alice", "Arena.txt", "one\ntwo\nthree\n", None);
    let ws = clone(&env, "ws", "alice");
    if !ignores_case(&ws) {
        return;
    }
    let bob = clone(&env, "bob", "bob");
    env.ok(&bob, "bob", &["mv", "Arena.txt", "arena.txt"]);
    env.ok(&bob, "bob", &["commit", "-m", "case"]);
    env.ok(&bob, "bob", &["push"]);
    write(&ws, "Arena.txt", "ONE\ntwo\nthree\n");
    env.ok(&ws, "alice", &["add", "Arena.txt"]);
    env.ok(&ws, "alice", &["commit", "-m", "edit"]);
    let out = env.run(&ws, "alice", &["pull", "--no-rebase"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert_eq!(names(&ws), ["arena.txt"]);
    assert_eq!(
        std::fs::read_to_string(ws.join("arena.txt")).unwrap(),
        "ONE\ntwo\nthree\n"
    );
    assert!(status(&env, &ws).is_empty());
}

const OLD: &str = "Content/Map.umap";
const NEW: &str = "Content/map.umap";

/// Alice has edited `OLD`, which the server renamed to `NEW` with content "two".
fn renamed_exclusive() -> (Env, PathBuf) {
    let env = start();
    env.seed("alice", OLD, "one", None);
    let ws = clone(&env, "ws", "alice");
    let bob = clone(&env, "bob", "bob");
    env.ok(&bob, "bob", &["lock", OLD]);
    env.ok(&bob, "bob", &["rm", OLD]);
    env.ok(&bob, "bob", &["commit", "-m", "remove"]);
    write(&bob, NEW, "two");
    env.ok(&bob, "bob", &["add", NEW]);
    env.ok(&bob, "bob", &["commit", "-m", "add"]);
    env.ok(&bob, "bob", &["push"]);
    for lock in [OLD, NEW] {
        env.run(&bob, "bob", &["unlock", lock]);
    }
    write(&ws, OLD, "mine");
    (env, ws)
}

#[test]
fn a_lock_of_the_new_case_before_the_pull_keeps_the_copy_as_an_edit_of_it() {
    let (env, ws) = renamed_exclusive();
    if !ignores_case(&ws) {
        return;
    }
    let out = env.run(&ws, "alice", &["lock", NEW]);
    let text = [out.stdout, out.stderr].concat();
    assert!(!String::from_utf8_lossy(&text).contains("revision 0"));
    env.ok(&ws, "alice", &["lock", NEW, "--keep-mine"]);
    let found = status(&env, &ws);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].ends_with(NEW), "{found:?}");
    env.ok(&ws, "alice", &["commit", NEW, "-m", "mine"]);
    env.ok(&ws, "alice", &["push"]);
    let bob = clone(&env, "bob2", "bob");
    assert_eq!(std::fs::read_to_string(bob.join(NEW)).unwrap(), "mine");
}

#[test]
fn two_files_differing_only_in_case_stay_two_files_on_a_disk_that_tells_them_apart() {
    let env = start();
    env.seed("alice", "keep.txt", "k", None);
    let ws = clone(&env, "ws", "alice");
    if ignores_case(&ws) {
        return;
    }
    write(&ws, "Foo.txt", "upper");
    write(&ws, "foo.txt", "lower");
    env.ok(&ws, "alice", &["add", "Foo.txt", "foo.txt"]);
    assert_eq!(status(&env, &ws), ["A  Foo.txt", "A  foo.txt"]);
}

/// The names under a pull that a local edit of the old name must not lose.
fn edited_then_renamed(stage: bool) -> (Env, PathBuf) {
    let env = start();
    env.seed("alice", "Arena.txt", "one\ntwo\nthree\n", None);
    let ws = clone(&env, "ws", "alice");
    let bob = clone(&env, "bob", "bob");
    env.ok(&bob, "bob", &["mv", "Arena.txt", "arena.txt"]);
    env.ok(&bob, "bob", &["commit", "-m", "case"]);
    env.ok(&bob, "bob", &["push"]);
    write(&ws, "Arena.txt", "ONE\ntwo\nthree\n");
    env.ok(&ws, "alice", &["add", "Arena.txt"]);
    env.ok(&ws, "alice", &["commit", "-m", "edit"]);
    write(&ws, "Arena.txt", "ONE\ntwo\nthree\nmine\n");
    if stage {
        env.ok(&ws, "alice", &["add", "Arena.txt"]);
    }
    (env, ws)
}

#[test]
fn a_pull_keeps_an_uncommitted_edit_of_a_file_the_server_renamed_to_another_case() {
    for stage in [false, true] {
        let (env, ws) = edited_then_renamed(stage);
        if !ignores_case(&ws) {
            return;
        }
        let out = env.run(&ws, "alice", &["pull", "--no-rebase"]);
        assert!(!out.status.success(), "staged {stage}");
        assert_eq!(
            std::fs::read_to_string(ws.join("Arena.txt")).unwrap(),
            "ONE\ntwo\nthree\nmine\n"
        );
    }
}

fn pyn(home: &Path, cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_pyn"))
        .args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("xdg"))
        .env("PYN_CONFIG_DIR", home.join("pyn-config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .envs(pyn_testkit::gitsrv::IDENTITY)
        .output()
        .unwrap()
}

#[test]
fn a_git_home_merge_that_removes_a_name_and_adds_it_in_another_case_keeps_the_new_one() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&home).unwrap();
    let run = |args: &[&str]| {
        let out = pyn(&home, &repo, args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let init = pyn(&home, tmp.path(), &["init-git", "repo"]);
    assert!(init.status.success());
    run(&["config", "core.ignorecase", "true"]);
    write(&repo, "a", "one\n");
    run(&["add", "a"]);
    run(&["commit", "-m", "base"]);
    run(&["switch", "-c", "side"]);
    run(&["mv", "a", "A"]);
    run(&["commit", "-m", "rename"]);
    run(&["switch", "main"]);
    write(&repo, "other", "x\n");
    run(&["add", "other"]);
    run(&["commit", "-m", "diverge"]);
    run(&["merge", "side", "-m", "merge"]);
    let found: Vec<_> = names(&repo).into_iter().filter(|n| n != ".git").collect();
    assert_eq!(found, ["A", "other"]);
}

#[test]
fn keep_mine_moves_a_change_staged_under_the_old_spelling_to_the_new_one() {
    let (env, ws) = renamed_exclusive();
    if !ignores_case(&ws) {
        return;
    }
    env.ok(&ws, "alice", &["add", OLD]);
    env.ok(&ws, "alice", &["lock", NEW, "--keep-mine"]);
    let found = status(&env, &ws);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].starts_with(['M', 'A']) && found[0].ends_with(NEW),
        "{found:?}"
    );
}

const BASE: &str = "one\ntwo\nthree\n";
const OURS: &str = "ONE\ntwo\nthree\n";
const THEIRS: &str = "one\ntwo\nTHREE\n";
const BOTH: &str = "ONE\ntwo\nTHREE\n";

/// Alice's and Bob's clones of a repository holding `Arena.txt`.
fn two_clones() -> (Env, PathBuf, PathBuf) {
    let env = start();
    env.seed("alice", "Arena.txt", BASE, None);
    let ws = clone(&env, "ws", "alice");
    let bob = clone(&env, "bob", "bob");
    (env, ws, bob)
}

/// Commits, as `user`, a rename of only the case, an edit, or both.
fn change(env: &Env, ws: &Path, user: &str, rename: bool, text: Option<&str>) {
    if rename {
        env.ok(ws, user, &["mv", "Arena.txt", "arena.txt"]);
    }
    if let Some(text) = text {
        let name = if rename { "arena.txt" } else { "Arena.txt" };
        write(ws, name, text);
        env.ok(ws, user, &["add", name]);
    }
    env.ok(ws, user, &["commit", "-m", "change"]);
}

fn other_commit(env: &Env, ws: &Path) {
    write(ws, "other", "o\n");
    env.ok(ws, "alice", &["add", "other"]);
    env.ok(ws, "alice", &["commit", "-m", "other"]);
}

fn assert_arena(env: &Env, ws: &Path, text: &str, what: &str) {
    // A disk may keep the old spelling of a file it renamed here itself, as under git.
    let found: Vec<_> = names(ws).into_iter().filter(|n| n != "other").collect();
    assert_eq!(found.len(), 1, "{what}: {found:?}");
    assert!(
        found[0].eq_ignore_ascii_case("arena.txt"),
        "{what}: {found:?}"
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("arena.txt")).unwrap(),
        text,
        "{what}"
    );
    assert!(status(env, ws).is_empty(), "{what}: {:?}", status(env, ws));
}

/// What a fresh clone of the pushed branch holds is what `ws` shows.
fn assert_pushed(env: &Env, ws: &Path, text: &str, what: &str) {
    env.ok(ws, "alice", &["push"]);
    let fresh = clone(env, "fresh", "alice");
    assert!(names(&fresh).contains(&"arena.txt".to_string()), "{what}");
    assert_arena(env, &fresh, text, what);
}

#[test]
fn a_local_case_rename_and_a_server_edit_merge_into_the_new_name() {
    // (local edit, pull flag, result), as git does each.
    for (mine, how, result) in [
        (None, "--no-rebase", THEIRS),
        (Some(OURS), "--no-rebase", BOTH),
        (None, "--rebase", THEIRS),
        (Some(OURS), "--rebase", BOTH),
    ] {
        let (env, ws, bob) = two_clones();
        if !ignores_case(&ws) {
            return;
        }
        let what = format!("{how}, local edit {}", mine.is_some());
        change(&env, &bob, "bob", false, Some(THEIRS));
        env.ok(&bob, "bob", &["push"]);
        change(&env, &ws, "alice", true, mine);
        env.ok(&ws, "alice", &["pull", how]);
        assert_arena(&env, &ws, result, &what);
        assert_pushed(&env, &ws, result, &what);
    }
}

#[test]
fn a_staged_case_rename_stops_a_pull_of_a_server_edit() {
    let (env, ws, bob) = two_clones();
    if !ignores_case(&ws) {
        return;
    }
    change(&env, &bob, "bob", false, Some(THEIRS));
    env.ok(&bob, "bob", &["push"]);
    env.ok(&ws, "alice", &["mv", "Arena.txt", "arena.txt"]);
    let out = env.run(&ws, "alice", &["pull", "--no-rebase"]);
    assert!(!out.status.success());
    assert_eq!(std::fs::read_to_string(ws.join("arena.txt")).unwrap(), BASE);
    assert_eq!(status(&env, &ws), ["R  Arena.txt -> arena.txt"]);
}

#[test]
fn pull_rebase_across_a_server_case_rename_keeps_the_local_change() {
    for (mine, result) in [(Some(OURS), OURS), (None, BASE)] {
        let (env, ws, bob) = two_clones();
        if !ignores_case(&ws) {
            return;
        }
        let what = format!("local edit {}", mine.is_some());
        change(&env, &bob, "bob", true, None);
        env.ok(&bob, "bob", &["push"]);
        match mine {
            Some(text) => change(&env, &ws, "alice", false, Some(text)),
            None => other_commit(&env, &ws),
        }
        env.ok(&ws, "alice", &["pull", "--rebase"]);
        assert_arena(&env, &ws, result, &what);
        assert_pushed(&env, &ws, result, &what);
    }
}

/// A local branch `up` that renamed `Arena.txt`, with `main` checked out again.
fn renaming_branch(env: &Env, ws: &Path, text: Option<&str>) {
    env.ok(ws, "alice", &["switch", "-c", "up"]);
    change(env, ws, "alice", true, text);
    env.ok(ws, "alice", &["switch", "main"]);
}

#[test]
fn merge_and_pick_of_a_case_rename_take_the_new_name() {
    for command in ["merge", "cherry-pick"] {
        for (mine, result) in [(None, BASE), (Some("other"), BASE), (Some(OURS), OURS)] {
            let (env, ws, _) = two_clones();
            if !ignores_case(&ws) {
                return;
            }
            let what = format!("{command}, main {mine:?}");
            renaming_branch(&env, &ws, None);
            match mine {
                Some("other") => other_commit(&env, &ws),
                Some(text) => change(&env, &ws, "alice", false, Some(text)),
                None => {}
            }
            env.ok(&ws, "alice", &[command, "up"]);
            assert_arena(&env, &ws, result, &what);
            assert_pushed(&env, &ws, result, &what);
        }
    }
}

#[test]
fn merge_and_pick_of_a_case_rename_keep_an_uncommitted_edit() {
    for command in ["merge", "cherry-pick"] {
        let (env, ws, _) = two_clones();
        if !ignores_case(&ws) {
            return;
        }
        renaming_branch(&env, &ws, None);
        other_commit(&env, &ws);
        write(&ws, "Arena.txt", "dirty\n");
        let out = env.run(&ws, "alice", &[command, "up"]);
        assert!(!out.status.success(), "{command}");
        assert_eq!(names(&ws), ["Arena.txt", "other"], "{command}");
        assert_eq!(
            std::fs::read_to_string(ws.join("Arena.txt")).unwrap(),
            "dirty\n"
        );
    }
}

#[test]
fn a_picked_rename_that_edits_the_same_lines_conflicts_under_the_new_name() {
    let (env, ws, _) = two_clones();
    if !ignores_case(&ws) {
        return;
    }
    renaming_branch(&env, &ws, Some("THEIRS\ntwo\nthree\n"));
    change(&env, &ws, "alice", false, Some(OURS));
    let out = env.run(&ws, "alice", &["cherry-pick", "up"]);
    assert!(!out.status.success());
    assert_eq!(names(&ws), ["arena.txt"]);
    let text = std::fs::read_to_string(ws.join("arena.txt")).unwrap();
    assert!(text.contains("ONE") && text.contains("THEIRS"), "{text}");
    write(&ws, "arena.txt", BOTH);
    env.ok(&ws, "alice", &["add", "arena.txt"]);
    env.ok(&ws, "alice", &["cherry-pick", "--continue"]);
    assert_arena(&env, &ws, BOTH, "continued");
}
