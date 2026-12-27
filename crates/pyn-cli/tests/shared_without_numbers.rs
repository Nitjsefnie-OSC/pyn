//! A server that gives shared versions no revision number (decision #2646): files are compared by content and commit.

use crate::common;

use std::path::{Path, PathBuf};

use common::{Env, REPO, make_writable, start, start_without_shared_numbers};
use pyn_core::{RepoId, RepoPath};
use serde_json::Value;

const A: &str = "Source/a.cpp";
const MAP: &str = "Content/m.umap";

fn clone_with(env: &Env, extra: &[&str]) -> PathBuf {
    env.seed("alice", A, "one", None);
    env.seed("alice", "Content/m.umap", "map", None);
    let ws = env.dir("ws");
    let source = env.source(REPO);
    let mut args = vec!["clone"];
    args.extend(extra);
    args.extend([source.as_str(), ws.to_str().unwrap()]);
    env.ok(&env.dir("home"), "alice", &args);
    pyn_git::canonicalize(&ws).unwrap()
}

fn json(env: &Env, ws: &Path, args: &[&str]) -> Value {
    serde_json::from_str(&env.ok(ws, "alice", args)).unwrap()
}

/// The `status --json` entry of `path`; null when it is clean and unlisted.
fn status_of(env: &Env, ws: &Path, path: &str, extra: &[&str]) -> Value {
    let mut args = vec!["status", "--json"];
    args.extend(extra);
    let all = json(env, ws, &args);
    let files = all["files"].as_array().unwrap();
    files
        .iter()
        .find(|f| f["path"] == path)
        .cloned()
        .unwrap_or_default()
}

fn states(entry: &Value) -> Vec<String> {
    let all = entry["states"].as_array().into_iter().flatten();
    all.map(|s| s.as_str().unwrap().to_string()).collect()
}

fn head_of(env: &Env, ws: &Path) -> String {
    let log = json(env, ws, &["log", "--json"]);
    log["entries"][0]["commit"].as_str().unwrap().to_string()
}

#[test]
fn a_workspace_without_local_commits_follows_shared_files_by_content() {
    let env = start_without_shared_numbers();
    let ws = clone_with(&env, &["--no-local-store"]);
    let cloned = head_of(&env, &ws);

    env.seed("alice", A, "two", Some(1));
    env.seed("alice", "Source/new.cpp", "new", None);
    let behind = status_of(&env, &ws, A, &[]);
    assert_eq!(states(&behind), ["behind"], "{behind}");
    assert_eq!(behind["revision"], Value::Null);
    assert_eq!(behind["base_commit"], cloned.as_str());
    let new = status_of(&env, &ws, "Source/new.cpp", &[]);
    assert_eq!(states(&new), ["new"], "{new}");

    env.ok(&ws, "alice", &["update"]);
    assert_eq!(std::fs::read_to_string(ws.join(A)).unwrap(), "two");
    assert_eq!(status_of(&env, &ws, A, &[]), Value::Null);
    assert_eq!(status_of(&env, &ws, "Source/new.cpp", &[]), Value::Null);
    // With no numbers the history says which side of a named commit the copy is on.
    let older = status_of(&env, &ws, A, &["--revision", &cloned]);
    assert_eq!(states(&older), ["ahead"], "{older}");

    std::fs::write(ws.join(A), "three").unwrap();
    env.ok(&ws, "alice", &["commit", A, "-m", "edit"]);
    assert_eq!(status_of(&env, &ws, A, &[]), Value::Null);

    env.ok(&ws, "alice", &["update", "--revision", &cloned]);
    assert_eq!(std::fs::read_to_string(ws.join(A)).unwrap(), "one");
    assert_eq!(states(&status_of(&env, &ws, A, &[])), ["behind"]);
    env.ok(&ws, "alice", &["verify"]);
}

#[test]
fn local_commits_of_shared_files_are_not_behind_and_log_marks_what_head_lacks() {
    let env = start_without_shared_numbers();
    let ws = clone_with(&env, &["--local-store"]);

    std::fs::write(ws.join(A), "mine").unwrap();
    env.ok(&ws, "alice", &["commit", "-a", "-m", "mine"]);
    let entry = status_of(&env, &ws, A, &[]);
    assert_eq!(states(&entry), ["local_commit"], "{entry}");
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(status_of(&env, &ws, A, &[]), Value::Null);

    env.seed("alice", A, "theirs", Some(2));
    env.ok(&ws, "alice", &["fetch"]);
    let entry = status_of(&env, &ws, A, &[]);
    assert_eq!(states(&entry), ["behind"], "{entry}");
    let log = json(&env, &ws, &["log", "--json"]);
    let in_head: Vec<_> = log["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["in_head"].as_bool().unwrap())
        .collect();
    assert_eq!(in_head[..2], [false, true], "{log}");

    env.ok(&ws, "alice", &["update"]);
    assert_eq!(std::fs::read_to_string(ws.join(A)).unwrap(), "theirs");
    assert_eq!(status_of(&env, &ws, A, &[]), Value::Null);
    env.ok(&ws, "alice", &["pull"]);
    assert_eq!(status_of(&env, &ws, A, &[]), Value::Null);
    env.ok(&ws, "alice", &["verify"]);
}

fn write(ws: &Path, path: &str, text: &str) {
    let file = ws.join(path);
    make_writable(&file);
    std::fs::write(file, text).unwrap();
}

#[test]
fn a_shared_file_that_became_exclusive_is_not_committed_over_the_newer_version() {
    for staged in [false, true] {
        let env = start_without_shared_numbers();
        let rules = |more: &str| {
            format!("[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\"{more}]\n")
        };
        env.seed("alice", ".pyn/pyn.toml", &rules(""), None);
        let ws = clone_with(&env, &["--local-store"]);
        env.seed("alice", A, "two", Some(1));
        let seed = env.dir("seed");
        env.ok(&seed, "alice", &["lock", ".pyn/pyn.toml"]);
        let flipped = rules(&format!(", \"{A}\""));
        env.seed("alice", ".pyn/pyn.toml", &flipped, Some(1));
        write(&ws, A, "mine");
        if staged {
            env.ok(&ws, "alice", &["add", A]);
        }
        env.ok(&ws, "alice", &["update"]);
        let err = env.fails(&ws, "alice", &["commit", "-a", "-m", "mine"]);
        assert!(err.contains("--keep-mine"), "{err}");
        env.ok(&ws, "alice", &["lock", "--keep-mine", A]);
        env.ok(&ws, "alice", &["commit", "-a", "-m", "mine"]);
        env.ok(&ws, "alice", &["push"]);
    }
}

#[test]
fn versions_without_numbers_are_read_by_content_in_diffs() {
    for store in ["--local-store", "--no-local-store"] {
        let env = start_without_shared_numbers();
        let ws = clone_with(&env, &[store]);
        env.seed("alice", A, "two", Some(1));
        env.ok(&ws, "alice", &["update"]);
        for args in [&["diff", "HEAD~1", "HEAD"][..], &["show"]] {
            let out = env.ok(&ws, "alice", args);
            assert!(out.contains("-one") && out.contains("+two"), "{out}");
        }
        env.ok(&ws, "alice", &["mv", A, "Source/b.cpp"]);
        let out = env.ok(&ws, "alice", &["diff", "--cached", "-M"]);
        assert!(out.contains("rename to Source/b.cpp"), "{out}");
        env.ok(&ws, "alice", &["status"]);
    }
}

// Moving a repository between homes is Unix only, as the git home is.
#[cfg(unix)]
#[test]
fn a_converted_repository_tracks_shared_files_without_numbers() {
    let env = start_without_shared_numbers();
    let ws = clone_with(&env, &["--local-store"]);
    env.ok(&ws, "alice", &["convert", "--home", "git", "--yes"]);
    env.ok(
        &ws,
        "alice",
        &[
            "--repo",
            "alice/moved",
            "convert",
            "--home",
            "pyn",
            "--yes",
            "--default-branch",
            "main",
        ],
    );
    let state = std::fs::read_to_string(ws.join(".pyn/local_only/state/files.toml")).unwrap();
    assert!(state.contains(A), "{state}");
}

#[test]
fn a_rebuilt_state_file_still_shows_changes_against_local_commits() {
    let env = start_without_shared_numbers();
    let ws = clone_with(&env, &["--local-store"]);
    write(&ws, A, "edited");
    std::fs::write(ws.join("Source/new.cpp"), "new").unwrap();
    env.ok(&ws, "alice", &["add", A, "Source/new.cpp"]);
    env.ok(&ws, "alice", &["commit", "-m", "local"]);
    write(&ws, A, "one");
    std::fs::remove_file(ws.join("Source/new.cpp")).unwrap();
    std::fs::remove_file(ws.join(".pyn/local_only/state/files.toml")).unwrap();
    for (path, state) in [(A, "modified"), ("Source/new.cpp", "deleted_locally")] {
        let entry = status_of(&env, &ws, path, &[]);
        assert!(states(&entry).contains(&state.to_string()), "{entry}");
    }
}

/// An exclusive file with no number, locked in a fresh clone without local commits.
fn locked_unnumbered(env: &Env) -> PathBuf {
    env.seed("alice", MAP, "map", None);
    let forgotten = [RepoPath::new(MAP).unwrap()];
    env.meta.forget_revisions(&RepoId::new("t"), &forgotten);
    let ws = env.dir("ws");
    let source = env.source(REPO);
    let args = ["clone", "--no-local-store", &source, ws.to_str().unwrap()];
    env.ok(&env.dir("home"), "alice", &args);
    let ws = pyn_git::canonicalize(&ws).unwrap();
    env.ok(&ws, "alice", &["lock", MAP]);
    ws
}

#[test]
fn a_locked_exclusive_file_without_a_number_can_be_committed() {
    for staged in [false, true] {
        let env = start();
        let ws = locked_unnumbered(&env);
        write(&ws, MAP, "mine");
        if staged {
            env.ok(&ws, "alice", &["add", MAP]);
            env.ok(&ws, "alice", &["commit", "-m", "mine"]);
        } else {
            env.ok(&ws, "alice", &["commit", MAP, "-m", "mine"]);
        }
        assert_eq!(status_of(&env, &ws, MAP, &[]), Value::Null);
    }
}

#[test]
fn a_locked_exclusive_file_without_a_number_can_be_removed() {
    let env = start();
    let ws = locked_unnumbered(&env);
    env.ok(&ws, "alice", &["rm", MAP]);
    env.ok(&ws, "alice", &["commit", "-m", "gone"]);
    assert_eq!(status_of(&env, &ws, MAP, &[]), Value::Null);
}

#[test]
fn an_exclusive_file_is_restored_to_a_version_without_a_number_by_its_commit() {
    let env = start();
    env.seed("alice", A, "one", None);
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
    let ws = pyn_git::canonicalize(&ws).unwrap();
    let first = env.ok(&ws, "alice", &["log", "--format=%H", "-n", "1"]);
    env.seed("alice", A, "two", Some(1));
    let policy = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Source/\"]\n";
    env.seed("alice", ".pyn/pyn.toml", policy, None);
    env.ok(&ws, "alice", &["update"]);
    env.ok(&ws, "alice", &["lock", A]);

    env.ok(
        &ws,
        "alice",
        &["restore", "--yes", "--source", first.trim(), A],
    );
    assert_eq!(env.ok(&ws, "alice", &["get", A]), "one");
}
