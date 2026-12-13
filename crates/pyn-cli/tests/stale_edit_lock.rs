//! `pyn lock` on an exclusive copy edited on an older revision: the lock is taken at the head, and commit and push refuse
//! the file until one side is kept (`--keep-mine`, `--take-theirs`).

use crate::common;

use std::path::{Path, PathBuf};

use common::{Env, REPO, start};
use serde_json::Value;

const MAP: &str = "Content/m.umap";

/// Alice's workspace holds revision 1 of the map with her edit on it; bob has published revision 2.
fn edited_behind(extra: &[&str]) -> (Env, PathBuf) {
    let env = start();
    env.seed("alice", MAP, "map one", None);
    let ws = env.dir("ws");
    let source = env.source(REPO);
    let mut args = vec!["clone"];
    args.extend(extra);
    args.extend([source.as_str(), ws.to_str().unwrap()]);
    env.ok(&env.dir("home"), "alice", &args);
    let ws = pyn_git::canonicalize(&ws).unwrap();
    env.seed("bob", MAP, "map two", Some(1));
    env.ok(&ws, "alice", &["edit", MAP]);
    std::fs::write(ws.join(MAP), "map mine").unwrap();
    (env, ws)
}

fn read(ws: &Path, path: &str) -> String {
    std::fs::read_to_string(ws.join(path)).unwrap()
}

fn json(out: &str) -> Value {
    serde_json::from_str(out.trim()).expect(out)
}

fn status_of(env: &Env, ws: &Path, path: &str) -> (Value, Value) {
    let doc = json(&env.ok(ws, "alice", &["status", "--json"]));
    let file = doc["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"] == path)
        .cloned()
        .unwrap_or(Value::Null);
    (file, doc["counts"].clone())
}

fn states(file: &Value) -> Vec<String> {
    file["states"]
        .as_array()
        .map(|s| s.iter().map(|v| v.as_str().unwrap().to_string()).collect())
        .unwrap_or_default()
}

fn exit_code(env: &Env, ws: &Path, args: &[&str]) -> (i32, String) {
    let out = env.run(ws, "alice", args);
    (
        out.status.code().unwrap(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn the_lock_is_granted_at_the_head_and_commit_refuses_the_edit_until_mine_is_kept() {
    let (env, ws) = edited_behind(&[]);

    let out = env.ok(&ws, "alice", &["lock", MAP]);
    assert!(out.contains(&format!("locked {MAP}")), "{out}");
    assert!(
        out.contains("revision 1") && out.contains("revision 2") && out.contains("--keep-mine"),
        "{out}"
    );
    assert_eq!(read(&ws, MAP), "map mine", "the edit is left in place");
    let held = env.fails(&env.dir("bob"), "bob", &["lock", MAP]);
    assert!(held.contains("lock_held"), "{held}");

    let (file, counts) = status_of(&env, &ws, MAP);
    assert!(states(&file).contains(&"needs_resolve".into()), "{file}");
    assert_eq!(counts["needs_resolve"], 1);
    let table = env.ok(&ws, "alice", &["status"]);
    assert!(table.contains("needs resolve"), "{table}");

    let (code, err) = exit_code(&env, &ws, &["commit", "-am", "mine"]);
    assert_eq!(code, 128, "{err}");
    assert!(err.contains(MAP) && err.contains("--take-theirs"), "{err}");
    let (code, err) = exit_code(&env, &ws, &["commit", MAP, "-m", "mine"]);
    assert_eq!(code, 128, "{err}");

    let out = env.ok(&ws, "alice", &["lock", "--keep-mine", MAP]);
    assert!(out.contains("kept your changes"), "{out}");
    assert_eq!(read(&ws, MAP), "map mine");
    let (file, counts) = status_of(&env, &ws, MAP);
    assert_eq!(states(&file), ["modified"], "{file}");
    assert_eq!(file["revision"], 2);
    assert_eq!(counts["needs_resolve"], 0);

    env.ok(&ws, "alice", &["commit", "-am", "mine"]);
    env.ok(&ws, "alice", &["push"]);
    let other = env.dir("other");
    env.ok(
        &env.dir("home"),
        "bob",
        &["clone", &env.source(REPO), other.to_str().unwrap()],
    );
    assert_eq!(read(&other, MAP), "map mine");
}

#[test]
fn taking_theirs_sets_the_edit_aside_and_json_reports_each_step() {
    let (env, ws) = edited_behind(&[]);
    env.ok(&ws, "alice", &["add", MAP]);

    let doc = json(&env.ok(&ws, "alice", &["lock", MAP, "--json"]));
    assert_eq!(doc["lock"]["path"], MAP);
    assert_eq!(doc["needs_resolve"]["base"], 1);
    assert_eq!(doc["needs_resolve"]["head"], 2);

    let doc = json(&env.ok(&ws, "alice", &["lock", "--take-theirs", MAP, "--json"]));
    assert_eq!(doc["lock"]["owner"], "alice");
    assert_eq!(doc["kept"], "theirs");
    assert_eq!(doc["set_aside"], format!("{MAP}.mine"));
    assert_eq!(read(&ws, MAP), "map two");
    assert_eq!(read(&ws, &format!("{MAP}.mine")), "map mine");
    assert!(
        !std::fs::metadata(ws.join(MAP))
            .unwrap()
            .permissions()
            .readonly(),
        "the lock keeps the new copy writable"
    );
    let (file, counts) = status_of(&env, &ws, MAP);
    assert_eq!(file["staged"], "-", "{file}");
    assert!(states(&file).is_empty(), "{file}");
    assert_eq!(counts["needs_resolve"], 0);

    std::fs::write(ws.join(MAP), "map mine").unwrap();
    let (code, err) = exit_code(&env, &ws, &["lock", "--take-theirs", MAP]);
    assert_eq!(code, 0, "an up-to-date copy is just locked: {err}");
}

#[test]
fn taking_theirs_on_the_policy_file_sets_the_edit_aside_beside_it() {
    const POLICY: &str = ".pyn/pyn.toml";
    let one = "[meta]\ndefault = \"exclusive\"\n";
    let two = "[meta]\ndefault = \"exclusive\"\n[shared]\npaths = [\"Notes/\"]\n";
    let env = start();
    let seed = |user: &str, text: &str, base: &[&str]| {
        let dir = env.dir("seed");
        let file = dir.join("upload");
        std::fs::write(&file, text).unwrap();
        let mut lock = vec!["lock", POLICY];
        lock.extend(base);
        env.ok(&dir, user, &lock);
        let mut commit = vec![
            "commit",
            POLICY,
            "--file",
            file.to_str().unwrap(),
            "-m",
            "policy",
        ];
        commit.extend(base);
        env.ok(&dir, user, &commit);
        env.run(&dir, user, &["unlock", POLICY]);
    };
    seed("alice", one, &[]);
    let ws = env.dir("ws");
    env.ok(
        &env.dir("home"),
        "alice",
        &["clone", &env.source(REPO), ws.to_str().unwrap()],
    );
    let ws = pyn_git::canonicalize(&ws).unwrap();
    let files = json(&env.ok(&ws, "alice", &["files", "--json"]));
    let base = files["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"] == POLICY)
        .expect("the policy is tracked")["revision"]
        .to_string();
    seed("bob", two, &["--base", &base]);
    env.ok(&ws, "alice", &["edit", POLICY]);
    std::fs::write(ws.join(POLICY), "# mine\n").unwrap();
    env.ok(&ws, "alice", &["lock", POLICY]);

    let doc = json(&env.ok(&ws, "alice", &["lock", "--take-theirs", POLICY, "--json"]));
    assert_eq!(doc["kept"], "theirs");
    assert_eq!(doc["set_aside"], ".pyn/pyn.toml.mine");
    assert_eq!(read(&ws, POLICY), two);
    assert_eq!(read(&ws, ".pyn/pyn.toml.mine"), "# mine\n");
    let (_, counts) = status_of(&env, &ws, POLICY);
    assert_eq!(counts["needs_resolve"], 0);

    std::fs::write(ws.join(POLICY), "# mine again\n").unwrap();
    let (code, err) = exit_code(&env, &ws, &["lock", "--take-theirs", POLICY]);
    assert_eq!(code, 0, "an up-to-date copy is just locked: {err}");
}

#[test]
fn without_the_store_the_kept_edit_is_committed_as_the_next_revision() {
    let (env, ws) = edited_behind(&["--no-local-store"]);
    env.ok(&ws, "alice", &["lock", MAP]);
    let (code, err) = exit_code(&env, &ws, &["commit", MAP, "-m", "mine"]);
    assert_eq!(code, 128, "{err}");
    assert!(err.contains("--keep-mine"), "{err}");

    env.ok(&ws, "alice", &["lock", "--keep-mine", MAP]);
    let out = env.ok(&ws, "alice", &["commit", MAP, "-m", "mine"]);
    assert!(out.contains("is now at revision 3"), "{out}");
}

#[test]
fn push_refuses_a_marked_path_in_a_local_commit() {
    let (env, ws) = edited_behind(&[]);
    std::fs::write(ws.join(MAP), "map one").unwrap();
    env.ok(&ws, "alice", &["update"]);
    env.ok(&ws, "alice", &["edit", MAP]);
    std::fs::write(ws.join(MAP), "map mine").unwrap();
    env.ok(&ws, "alice", &["commit", "-am", "mine"]);
    // A mark left by a guided lock that was never resolved, on the revision the commit was made from.
    std::fs::write(
        ws.join(".pyn/local_only/state/needs_resolve.toml"),
        format!("[files.\"{MAP}\"]\nbase = 2\nhead = 3\n"),
    )
    .unwrap();
    let (code, err) = exit_code(&env, &ws, &["push"]);
    assert_eq!(code, 128, "{err}");
    assert!(
        err.contains("needs resolve") && err.contains("--keep-mine"),
        "{err}"
    );
}

#[test]
fn update_and_pull_bring_exclusive_files_to_the_head_while_someone_holds_the_lock() {
    let env = start();
    env.seed("alice", MAP, "map one", None);
    let clone = |name: &str| {
        let ws = env.dir(name);
        env.ok(
            &env.dir("home"),
            "alice",
            &["clone", &env.source(REPO), ws.to_str().unwrap()],
        );
        pyn_git::canonicalize(&ws).unwrap()
    };
    let (a, b) = (clone("a"), clone("b"));
    env.seed("bob", MAP, "map two", Some(1));
    env.ok(&env.dir("seed"), "bob", &["lock", MAP]);

    env.ok(&a, "alice", &["update"]);
    assert_eq!(read(&a, MAP), "map two");
    env.ok(&b, "alice", &["pull"]);
    assert_eq!(read(&b, MAP), "map two");
    for ws in [&a, &b] {
        assert!(
            std::fs::metadata(ws.join(MAP))
                .unwrap()
                .permissions()
                .readonly(),
            "bob holds the lock, so the copy stays read-only"
        );
    }
}
