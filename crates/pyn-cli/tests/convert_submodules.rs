//! Submodule entries moved to a pyn server and back (pyn#2559): kept, shown as git shows them, and never files.

use crate::common;
use crate::convert_to_pyn::{MAIN, NEW, convert, git, ok, server_heads};

use std::path::{Path, PathBuf};

use common::{Env, start_empty, start_without_empty_commits};

const FIRST: &str = "1111111111111111111111111111111111111111";
const SECOND: &str = "2222222222222222222222222222222222222222";
const GONE: &str = "3333333333333333333333333333333333333333";

fn entry(dir: &Path, path: &str, id: &str, message: &str) {
    let info = format!("160000,{id},{path}");
    git(dir, &["update-index", "--add", "--cacheinfo", &info]);
    std::fs::create_dir_all(dir.join(path)).unwrap();
    git(dir, &["commit", "-q", "-m", message]);
}

fn file(dir: &Path, path: &str, text: &str, message: &str) {
    std::fs::write(dir.join(path), text).unwrap();
    git(dir, &["add", path]);
    git(dir, &["commit", "-q", "-m", message]);
}

/// `lib` added and moved, `old` added and dropped again, an empty commit, and a branch without any of them.
fn fixture(env: &Env) -> PathBuf {
    let dir = env.dir("git");
    git(&dir, &["init", "-q", "-b", "main"]);
    file(&dir, "a.txt", "a\n", "first");
    git(&dir, &["branch", "bare"]);
    entry(&dir, "old", GONE, "add old");
    entry(&dir, "lib", FIRST, "add lib");
    git(&dir, &["commit", "-q", "--allow-empty", "-m", "nothing"]);
    git(&dir, &["rm", "-q", "--cached", "old"]);
    git(&dir, &["commit", "-q", "-m", "drop old"]);
    std::fs::remove_dir(dir.join("old")).unwrap();
    entry(&dir, "lib", SECOND, "move lib");
    file(&dir, "a.txt", "b\n", "change a");
    // as a submodule that is checked out
    std::fs::write(dir.join("lib/inner.txt"), "theirs\n").unwrap();
    dir
}

fn padded(id: &str) -> String {
    format!("{id}{}", "0".repeat(24))
}

fn clean(env: &Env, ws: &Path) {
    let out = env.ok(ws, "alice", &["status", "--short"]);
    assert_eq!(out, "", "{out}");
}

fn empty_folder(path: &Path) -> bool {
    path.is_dir() && std::fs::read_dir(path).unwrap().next().is_none()
}

fn moved() -> (Env, PathBuf, PathBuf) {
    let env = start_empty();
    let dir = fixture(&env);
    let out = convert(&env, &dir, &MAIN);
    ok(&out);
    let said = String::from_utf8_lossy(&out.stderr);
    for line in [
        format!("lib {FIRST}"),
        format!("lib {SECOND}"),
        format!("old {GONE}"),
    ] {
        assert!(said.contains(&line), "{line}: {said}");
    }
    let root = env.dir("clones");
    env.ok(
        &root,
        "alice",
        &["clone", &format!("{}/{NEW}", env.url), "ws"],
    );
    let ws = root.join("ws");
    (env, dir, ws)
}

#[test]
fn a_history_with_submodules_moves_to_a_server_and_back_naming_the_same_commits() {
    let (env, dir, ws) = moved();
    assert_eq!(server_heads(&env, NEW).len(), 2);
    clean(&env, &dir);
    assert!(empty_folder(&ws.join("lib")));
    assert!(!ws.join("old").exists());
    clean(&env, &ws);
    env.ok(&ws, "alice", &["verify"]);

    env.ok(&ws, "alice", &["convert", "--home", "git", "--yes"]);
    let staged = git(&ws, &["ls-files", "-s", "lib"]);
    assert!(
        staged.starts_with(&format!("160000 {}", padded(SECOND))),
        "{staged}"
    );
    assert_eq!(git(&ws, &["status", "--porcelain"]), "");
    let history = git(&ws, &["log", "--format=%s", "--raw", "--no-abbrev"]);
    for id in [FIRST, SECOND, GONE] {
        assert!(history.contains(&padded(id)), "{id}: {history}");
    }
}

#[test]
fn a_submodule_is_shown_as_git_shows_it_and_is_no_file() {
    let (env, dir, ws) = moved();
    // the server's history ends with the commit of the policy
    for (ours, theirs) in [
        (
            &["diff", "HEAD~3", "HEAD~2"][..],
            &["diff", "HEAD~2", "HEAD~1"][..],
        ),
        (&["diff", "HEAD~7", "HEAD~5"], &["diff", "HEAD~6", "HEAD~4"]),
        (&["diff", "HEAD~3"], &["diff", "HEAD~2"]),
    ] {
        let lines = |text: String| -> Vec<String> {
            text.lines()
                .filter(|l| !l.starts_with("index ") && !l.contains(".pyn/"))
                .map(str::to_string)
                .collect()
        };
        let got = lines(env.ok(&ws, "alice", ours));
        let want = lines(git(&dir, theirs));
        let link = |l: &[String]| -> Vec<String> {
            l.iter()
                .filter(|l| l.contains("Subproject"))
                .cloned()
                .collect()
        };
        assert_eq!(link(&got), link(&want), "{ours:?}: {got:?}");
        assert!(!link(&want).is_empty(), "{theirs:?}");
    }
    let log = env.ok(&ws, "alice", &["log", "--name-status", "--format=%s"]);
    let theirs = git(&dir, &["log", "--name-status", "--format=%s"]);
    assert!(log.ends_with(&theirs), "{log}\n---\n{theirs}");
    let shown = env.ok(&ws, "alice", &["show", "HEAD~2"]);
    assert!(
        shown.contains(&format!("+Subproject commit {SECOND}")),
        "{shown}"
    );
    let listed = env.ok(&ws, "alice", &["ls"]);
    assert!(
        listed.contains("submodule") && listed.contains(SECOND),
        "{listed}"
    );

    std::fs::write(ws.join("lib/inner.txt"), "theirs\n").unwrap();
    clean(&env, &ws);
    let added = env.run(&ws, "alice", &["add", "lib/inner.txt"]);
    let said = String::from_utf8_lossy(&added.stderr);
    assert!(
        !added.status.success() && said.contains("is in submodule 'lib'"),
        "{said}"
    );
}

#[test]
fn the_folder_follows_the_commit_that_is_checked_out() {
    let (env, _, ws) = moved();
    env.ok(&ws, "alice", &["switch", "bare"]);
    assert!(!ws.join("lib").exists());
    clean(&env, &ws);
    env.ok(&ws, "alice", &["switch", "main"]);
    assert!(empty_folder(&ws.join("lib")));
    clean(&env, &ws);
    // local work over a submodule keeps it
    std::fs::write(ws.join("a.txt"), "c\n").unwrap();
    env.ok(&ws, "alice", &["stash"]);
    env.ok(&ws, "alice", &["stash", "pop"]);
    env.ok(&ws, "alice", &["commit", "-a", "-m", "over lib"]);
    env.ok(&ws, "alice", &["push"]);
    env.ok(&ws, "alice", &["switch", "bare"]);
    std::fs::write(ws.join("b.txt"), "b\n").unwrap();
    env.ok(&ws, "alice", &["add", "b.txt"]);
    env.ok(&ws, "alice", &["commit", "-m", "on bare"]);
    let root = ws.parent().unwrap().to_path_buf();
    env.ok(
        &root,
        "alice",
        &["clone", &format!("{}/{NEW}", env.url), "other"],
    );
    let other = root.join("other");
    env.ok(&ws, "alice", &["push"]);
    env.ok(&other, "alice", &["switch", "bare"]);
    assert!(!other.join("lib").exists());
    env.ok(&ws, "alice", &["merge", "main"]);
    assert!(empty_folder(&ws.join("lib")));
    clean(&env, &ws);
    env.ok(&ws, "alice", &["push"]);
    env.ok(&other, "alice", &["pull"]);
    assert!(empty_folder(&other.join("lib")));
    clean(&env, &other);
    env.ok(&other, "alice", &["worktree", "add", "../linked", "main"]);
    assert!(empty_folder(&root.join("linked/lib")));
}

#[test]
fn a_server_that_keeps_no_submodules_is_refused_before_anything_is_sent() {
    // the older server this stands for has neither capability
    let env = start_without_empty_commits();
    let dir = env.dir("old-server");
    git(&dir, &["init", "-q", "-b", "main"]);
    file(&dir, "a.txt", "a\n", "first");
    entry(&dir, "lib", FIRST, "add lib");
    let out = convert(&env, &dir, &MAIN);
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(128), "{said}");
    assert!(said.contains("holds submodules"), "{said}");
    assert!(!dir.join(".pyn").exists(), "{said}");
}

#[test]
fn a_workspace_with_local_commits_off_clones_a_history_with_submodules() {
    let (env, _, ws) = moved();
    let root = ws.parent().unwrap().to_path_buf();
    let from = format!("{}/{NEW}", env.url);
    env.ok(
        &root,
        "alice",
        &["clone", "--no-local-store", &from, "bare"],
    );
    clean(&env, &root.join("bare"));
    env.ok(&root.join("bare"), "alice", &["log", "--stat"]);
    env.ok(&root.join("bare"), "alice", &["show", "HEAD~2"]);
}

#[test]
fn a_work_tree_with_something_in_a_submodule_folder_is_removed_only_by_force() {
    let (env, _, ws) = moved();
    let linked = ws.parent().unwrap().join("linked");
    let add = ["worktree", "add", "--detach", "../linked", "main"];
    let remove = ["worktree", "remove", "../linked"];
    env.ok(&ws, "alice", &add);
    env.ok(&ws, "alice", &remove);
    assert!(!linked.exists());
    // git refuses the repository and removes the plain file, which nothing else holds
    for inside in ["lib/.git", "lib/notes.txt"] {
        env.ok(&ws, "alice", &add);
        if inside.ends_with(".git") {
            git(&linked.join("lib"), &["init", "-q"]);
        } else {
            std::fs::write(linked.join(inside), "mine\n").unwrap();
        }
        let out = env.run(&ws, "alice", &remove);
        assert!(!out.status.success(), "{inside}");
        assert!(linked.join(inside).exists(), "{inside}");
        env.ok(
            &ws,
            "alice",
            &["worktree", "remove", "--force", "../linked"],
        );
        assert!(!linked.exists(), "{inside}");
    }
}

#[test]
fn a_workspace_with_local_commits_off_moves_to_git_with_its_submodule_folders() {
    let (env, _, ws) = moved();
    let root = ws.parent().unwrap().to_path_buf();
    let from = format!("{}/{NEW}", env.url);
    env.ok(
        &root,
        "alice",
        &["clone", "--no-local-store", &from, "bare"],
    );
    let bare = root.join("bare");
    env.ok(&bare, "alice", &["convert", "--home", "git", "--yes"]);
    assert!(empty_folder(&bare.join("lib")));
    std::fs::write(bare.join("a.txt"), "c\n").unwrap();
    git(&bare, &["commit", "-q", "-a", "-m", "after"]);
    let staged = git(&bare, &["ls-files", "-s", "lib"]);
    assert!(
        staged.starts_with(&format!("160000 {}", padded(SECOND))),
        "{staged}"
    );
}

#[test]
fn a_history_converted_again_is_warned_about_with_the_original_ids() {
    let (env, _, ws) = moved();
    env.ok(&ws, "alice", &["convert", "--home", "git", "--yes"]);
    let mut args = vec!["--repo", "alice/again", "convert", "--home", "pyn", "--yes"];
    args.extend(MAIN);
    let out = env.run(&ws, "alice", &args);
    ok(&out);
    let said = String::from_utf8_lossy(&out.stderr);
    for line in [format!("lib {SECOND}"), format!("old {GONE}")] {
        assert!(said.lines().any(|l| l.trim() == line), "{line}: {said}");
    }
}
