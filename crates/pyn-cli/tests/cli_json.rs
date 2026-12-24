//! `--json` output: the versioned shapes in docs/cli-json.md, the server's error codes and the unchanged exit codes.

use crate::common;
use crate::common::start_without_shared_numbers;

use common::{REPO, start};
use serde_json::Value;

fn json(out: &str) -> Value {
    serde_json::from_str(out.trim()).unwrap_or_else(|e| panic!("not JSON ({e}): {out}"))
}

#[test]
fn listings_and_results_are_versioned_json() {
    let env = start_without_shared_numbers();
    env.seed("alice", "Source/a.cpp", "a", None);
    let home = env.dir("home");

    let lock = json(&env.ok(&home, "alice", &["lock", "Content/m.umap", "--json"]));
    assert_eq!(lock["version"], 1);
    assert_eq!(lock["lock"]["owner"], "alice");
    assert_eq!(lock["lock"]["path"], "Content/m.umap");

    let locks = json(&env.ok(&home, "alice", &["locks", "--json"]));
    assert_eq!(locks["locks"][0]["path"], "Content/m.umap");
    let mine = json(&env.ok(&home, "alice", &["locks", "--mine", "--json"]));
    assert_eq!(mine["locks"][0]["name"], "game");

    let files = json(&env.ok(&home, "alice", &["files", "--json"]));
    assert!(
        files["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["path"] == "Source/a.cpp"
                && f["mode"] == "shared"
                && f["revision"].is_null())
    );
    let ls = json(&env.ok(&home, "alice", &["ls", "--json"]));
    assert_eq!(ls["path"], "");
    assert!(ls["entries"].as_array().unwrap().len() >= 2);

    let summary = json(&env.ok(&home, "alice", &["summary", "--json"]));
    assert_eq!(summary["summary"]["locks"][0]["owner"], "alice");

    let me = json(&env.ok(&home, "alice", &["whoami", "--json"]));
    assert_eq!(
        (me["user"].as_str(), me["repo"].as_str()),
        (Some("alice"), Some(REPO))
    );
    assert!(me["permissions"].is_array());

    let unlock = json(&env.ok(&home, "alice", &["unlock", "Content/m.umap", "--json"]));
    assert_eq!(unlock["unlocked"], "Content/m.umap");
}

#[test]
fn a_refused_lock_carries_the_code_and_the_holder_with_the_same_exit_code() {
    let env = start();
    let home = env.dir("home");
    env.ok(&home, "bob", &["lock", "Content/m.umap"]);

    let plain = env.run(&home, "alice", &["lock", "Content/m.umap"]);
    let out = env.run(&home, "alice", &["lock", "Content/m.umap", "--json"]);
    assert_eq!(out.status.code(), plain.status.code());
    let doc = json(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(doc["version"], 1);
    assert_eq!(doc["error"]["code"], "lock_held");
    assert_eq!(doc["error"]["status"], 409);
    assert_eq!(doc["error"]["lock"]["owner"], "bob");
    assert!(doc["error"]["lock"]["expires_at"].is_string());
}

#[test]
fn status_lists_changed_files_with_state_tokens_and_counts() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "a one", None);
    let ws = env.dir("ws");
    env.ok(
        &env.dir("home"),
        "alice",
        &["clone", &env.source(REPO), ws.to_str().unwrap()],
    );
    let ws = pyn_git::canonicalize(&ws).unwrap();
    std::fs::write(ws.join("Source/a.cpp"), "edited").unwrap();
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);

    let doc = json(&env.ok(&ws, "alice", &["status", "--json"]));
    assert_eq!(doc["version"], 1);
    let files = doc["files"].as_array().unwrap();
    let a = files.iter().find(|f| f["path"] == "Source/a.cpp").unwrap();
    assert_eq!(a["states"][0], "modified");
    let m = files
        .iter()
        .find(|f| f["path"] == "Content/m.umap")
        .unwrap();
    assert_eq!(m["lock"]["owner"], "alice");
    assert_eq!(m["lock"]["mine"], true);
    assert_eq!(doc["counts"]["modified"], 1);
    assert_eq!(doc["counts"]["locked_by_you"], 1);
    assert_eq!(doc["branch"], "main");
}

#[test]
fn other_failures_and_unsupported_commands() {
    let env = start();
    let home = env.dir("home");
    let out = env.run(&home, "alice", &["unlock", "Content/none.umap", "--json"]);
    assert_eq!(out.status.code(), Some(128));
    let doc = json(&String::from_utf8_lossy(&out.stdout));
    assert!(doc["error"]["code"].is_string());

    let out = env.run(&home, "alice", &["verify", "--json"]);
    assert_eq!(out.status.code(), Some(129));
}

fn clone(env: &common::Env, name: &str, extra: &[&str]) -> std::path::PathBuf {
    let ws = env.dir(name);
    let source = env.source(REPO);
    let mut args = vec!["clone"];
    args.extend(extra);
    args.extend([source.as_str(), ws.to_str().unwrap()]);
    env.ok(&env.dir("home"), "alice", &args);
    pyn_git::canonicalize(&ws).unwrap()
}

fn commit_local(env: &common::Env, ws: &std::path::Path, path: &str, text: &str, message: &str) {
    std::fs::write(ws.join(path), text).unwrap();
    env.ok(ws, "alice", &["add", path]);
    env.ok(ws, "alice", &["commit", "-m", message]);
}

fn ids(doc: &Value, key: &str) -> Vec<Value> {
    doc["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e[key].clone())
        .collect()
}

#[test]
fn branch_lists_heads_and_the_current_branch() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "a", None);
    let ws = clone(&env, "ws", &["--local-store"]);
    let server_head =
        json(&env.ok(&ws, "alice", &["log", "--json", "-n", "1"]))["entries"][0]["commit"].clone();

    let doc = json(&env.ok(&ws, "alice", &["branch", "--json"]));
    assert_eq!(doc["version"], 1);
    assert_eq!(doc["current"], "main");
    assert_eq!(doc["branches"][0]["name"], "main");
    assert_eq!(doc["branches"][0]["head"], server_head);
    assert_eq!(doc["branches"][0]["ahead"], 0);

    commit_local(&env, &ws, "Source/a.cpp", "b", "local edit");
    env.ok(&ws, "alice", &["branch", "topic"]);
    let doc = json(&env.ok(&ws, "alice", &["branch", "--list", "--json"]));
    let main = &doc["branches"][0];
    assert_eq!((&main["name"], &main["ahead"]), (&"main".into(), &1.into()));
    assert_ne!(main["head"], server_head);
    let topic = &doc["branches"][1];
    assert_eq!(topic["name"], "topic");
    assert!(topic.get("ahead").is_none());

    let plain = clone(&env, "plain", &["--no-local-store"]);
    let doc = json(&env.ok(&plain, "alice", &["branch", "--json"]));
    assert_eq!(doc["current"], "main");
    assert_eq!(doc["branches"][0]["head"], server_head);

    for args in [
        &["branch", "-d", "topic", "--json"][..],
        &["branch", "-a", "--json"],
    ] {
        assert_eq!(
            env.run(&ws, "alice", args).status.code(),
            Some(129),
            "{args:?}"
        );
    }
}

#[test]
fn log_lists_commits_and_path_revisions_newest_first() {
    let env = start_without_shared_numbers();
    env.seed("alice", "Source/a.cpp", "one", None);
    env.seed("alice", "Source/a.cpp", "two", Some(1));
    env.seed("alice", "Source/b.cpp", "bee", None);
    let ws = clone(&env, "ws", &["--local-store"]);
    commit_local(&env, &ws, "Source/a.cpp", "three", "local edit\n\nbody");

    let doc = json(&env.ok(&ws, "alice", &["log", "--json"]));
    assert_eq!(doc["version"], 1);
    assert_eq!(ids(&doc, "published"), [false, true, true, true]);
    let first = &doc["entries"][0];
    assert_eq!(first["summary"], "local edit");
    assert_eq!(first["body"], "body\n");
    assert_eq!(doc["entries"][1]["body"], "");
    assert_eq!(first["author"], "alice");
    assert!(first["at"].as_str().unwrap().ends_with('Z'));
    assert_eq!(
        json(&env.ok(&ws, "alice", &["log", "--json", "-n", "2"]))["entries"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let doc = json(&env.ok(&ws, "alice", &["log", "--json", "Source/a.cpp"]));
    assert_eq!(
        ids(&doc, "revision"),
        [Value::Null, Value::Null, Value::Null]
    );
    assert_eq!(ids(&doc, "published"), [false, true, true]);
    assert_eq!(doc["entries"][0]["commit"], first["commit"]);
    assert_eq!(doc["entries"][0]["body"], "body\n");
    assert_eq!(doc["entries"][1]["body"], "");
    assert_eq!(doc["entries"][1]["deleted"], false);
    let doc = json(&env.ok(
        &ws,
        "alice",
        &["log", "--json", "--limit", "2", "--", "Source/a.cpp"],
    ));
    assert_eq!(ids(&doc, "revision"), [Value::Null, Value::Null]);

    for args in [
        &["log", "--json", "--filter", "*.cpp"][..],
        &["log", "--json", "--oneline"],
        &["log", "--json", "--author", "alice"],
    ] {
        assert_eq!(
            env.run(&ws, "alice", args).status.code(),
            Some(129),
            "{args:?}"
        );
    }
}

#[test]
fn a_git_repository_refuses_branch_and_log_json() {
    let env = start();
    let repo = env.dir("git");
    env.ok(&repo, "alice", &["init-git"]);
    for args in [&["log", "--json"][..], &["branch", "--json"]] {
        assert_eq!(
            env.run(&repo, "alice", args).status.code(),
            Some(129),
            "{args:?}"
        );
    }
}

#[test]
fn log_body_keeps_every_paragraph_whole() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one", None);
    let ws = clone(&env, "ws", &["--local-store"]);
    let long = "x".repeat(20_000);
    let message = format!("subject\n\nfirst paragraph\nsecond line\n\n{long}");
    commit_local(&env, &ws, "Source/a.cpp", "two", &message);

    let want = format!("first paragraph\nsecond line\n\n{long}\n");
    let doc = json(&env.ok(&ws, "alice", &["log", "--json"]));
    assert_eq!(doc["entries"][0]["summary"], "subject");
    assert_eq!(doc["entries"][0]["body"], want.as_str());
    let doc = json(&env.ok(&ws, "alice", &["log", "--json", "Source/a.cpp"]));
    assert_eq!(doc["entries"][0]["body"], want.as_str());
}
