//! The last commit of a clone whose newest commits are only local: what `checkout --` and `diff` take from it, and the
//! revisions `status` measures it by.

use crate::common;
use crate::common::start_without_shared_numbers;

use std::path::{Path, PathBuf};

use common::{Env, REPO};

/// A clone of a repository with `a.txt` and the exclusive `Content/m.umap`, both at revision 1.
fn clone() -> (Env, PathBuf) {
    let env = start_without_shared_numbers();
    env.seed("alice", "a.txt", "one\n", None);
    env.seed("alice", "Content/m.umap", "one", None);
    let ws = env.dir("ws");
    let source = env.source(REPO);
    let args = ["clone", source.as_str(), ws.to_str().unwrap()];
    env.ok(&env.dir("home"), "alice", &args);
    (env, ws)
}

fn write(ws: &Path, path: &str, text: &str) {
    std::fs::write(ws.join(path), text).unwrap();
}

fn read(ws: &Path, path: &str) -> String {
    std::fs::read_to_string(ws.join(path)).unwrap()
}

/// The `+` and `-` lines of `pyn diff`.
fn changes(env: &Env, ws: &Path, args: &[&str]) -> Vec<String> {
    let all: Vec<&str> = ["diff"].iter().chain(args).copied().collect();
    let out = env.ok(ws, "alice", &all);
    let changed =
        |l: &&str| l.starts_with(['+', '-']) && !l.starts_with("+++") && !l.starts_with("---");
    out.lines().filter(changed).map(str::to_string).collect()
}

/// The revision and the states `status` gives `path`; none when it is not listed.
fn status_of(env: &Env, ws: &Path, path: &str) -> Option<(Option<u64>, Vec<String>)> {
    let out = env.ok(ws, "alice", &["--json", "status"]);
    let doc: serde_json::Value = serde_json::from_str(&out).unwrap();
    let file = doc["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"] == path)?;
    let states = file["states"].as_array().unwrap().iter();
    let states = states.map(|s| s.as_str().unwrap().to_string()).collect();
    Some((file["revision"].as_u64(), states))
}

#[test]
fn a_file_goes_back_to_the_local_commit_and_not_to_what_was_pushed() {
    let (env, ws) = clone();
    write(&ws, "a.txt", "two\n");
    env.ok(&ws, "alice", &["commit", "-am", "two"]);
    write(&ws, "a.txt", "three\n");
    assert_eq!(changes(&env, &ws, &[]), ["-two", "+three"]);
    env.ok(&ws, "alice", &["checkout", "--", "a.txt"]);
    assert_eq!(read(&ws, "a.txt"), "two\n");
    assert_eq!(changes(&env, &ws, &[]), Vec::<String>::new());

    std::fs::remove_file(ws.join("a.txt")).unwrap();
    env.ok(&ws, "alice", &["checkout", "--", "."]);
    assert_eq!(read(&ws, "a.txt"), "two\n");
}

#[test]
fn a_staged_file_goes_back_to_what_is_staged() {
    let (env, ws) = clone();
    write(&ws, "a.txt", "two\n");
    env.ok(&ws, "alice", &["commit", "-am", "two"]);
    write(&ws, "a.txt", "staged\n");
    write(&ws, "new.txt", "staged\n");
    env.ok(&ws, "alice", &["add", "a.txt", "new.txt"]);
    write(&ws, "a.txt", "later\n");
    write(&ws, "new.txt", "later\n");
    assert_eq!(changes(&env, &ws, &["a.txt"]), ["-staged", "+later"]);
    assert_eq!(
        changes(&env, &ws, &["--cached", "a.txt"]),
        ["-two", "+staged"]
    );
    env.ok(&ws, "alice", &["checkout", "--", "a.txt", "new.txt"]);
    assert_eq!(read(&ws, "a.txt"), "staged\n");
    assert_eq!(read(&ws, "new.txt"), "staged\n");
    let status = env.ok(&ws, "alice", &["status", "--short"]);
    assert_eq!(status, "M  a.txt\nA  new.txt\n");

    env.ok(&ws, "alice", &["rm", "-f", "a.txt"]);
    let said = env.fails(&ws, "alice", &["checkout", "--", "a.txt"]);
    assert!(said.contains("restore --staged"), "{said}");
}

#[test]
fn a_file_of_a_local_commit_is_not_behind_after_a_switch_or_a_reset() {
    let (env, ws) = clone();
    write(&ws, "a.txt", "two\n");
    env.ok(&ws, "alice", &["commit", "-am", "two"]);
    let committed = Some((None, vec!["local_commit".to_string()]));
    assert_eq!(status_of(&env, &ws, "a.txt"), committed);
    env.ok(&ws, "alice", &["switch", "main"]);
    assert_eq!(status_of(&env, &ws, "a.txt"), committed);
    env.ok(&ws, "alice", &["reset", "--hard", "--yes"]);
    assert_eq!(status_of(&env, &ws, "a.txt"), committed);
    env.ok(&ws, "alice", &["switch", "-c", "topic", "origin/main"]);
    assert_eq!(read(&ws, "a.txt"), "one\n");
    assert_eq!(status_of(&env, &ws, "a.txt"), None);
    env.ok(&ws, "alice", &["switch", "main"]);
    assert_eq!(status_of(&env, &ws, "a.txt"), committed);

    // A newer revision on the server is one the branch is behind, until it is merged.
    env.seed("alice", "a.txt", "server\n", Some(1));
    let (revision, states) = status_of(&env, &ws, "a.txt").unwrap();
    assert_eq!(revision, None);
    assert_eq!(states, ["behind", "local_commit"]);
    env.fails(&ws, "alice", &["pull"]);
    write(&ws, "a.txt", "both\n");
    env.ok(&ws, "alice", &["add", "a.txt"]);
    env.ok(&ws, "alice", &["commit", "-m", "merged"]);
    env.ok(&ws, "alice", &["switch", "topic"]);
    env.ok(&ws, "alice", &["switch", "main"]);
    let merged = Some((None, vec!["local_commit".to_string()]));
    assert_eq!(status_of(&env, &ws, "a.txt"), merged);
}

#[test]
fn a_switch_without_the_server_leaves_nothing_behind_once_it_answers() {
    let (env, ws) = clone();
    write(&ws, "a.txt", "two\n");
    env.ok(&ws, "alice", &["commit", "-am", "two"]);
    env.ok(&ws, "alice", &["branch", "topic"]);
    let config = ws.join(".pyn/local_only/config.toml");
    assert!(config.exists());
    let away = [("PYN_SERVER", "http://127.0.0.1:1")];
    let out = env.run_with_vars(&ws, "alice", &["switch", "topic"], "UTC", &away);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    env.ok(&ws, "alice", &["branch", "-u", "origin/main"]);
    assert_eq!(status_of(&env, &ws, "Content/m.umap"), None);
    let committed = Some((None, vec!["local_commit".to_string()]));
    assert_eq!(status_of(&env, &ws, "a.txt"), committed);
}

#[test]
fn an_exclusive_file_committed_before_a_switch_is_pushed_after_it() {
    let (env, ws) = clone();
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    write(&ws, "Content/m.umap", "two");
    env.ok(&ws, "alice", &["commit", "-am", "two"]);
    env.ok(&ws, "alice", &["switch", "-c", "topic", "origin/main"]);
    env.ok(&ws, "alice", &["switch", "main"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(status_of(&env, &ws, "Content/m.umap"), None);
}
