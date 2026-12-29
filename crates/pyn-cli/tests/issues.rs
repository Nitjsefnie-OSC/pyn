//! `pyn issue` and `pyn label` on a pyn server.

use crate::common;

use common::{Env, REPO, cell_rows, start, start_with_repo_and_accounts, start_without_issues};
use serde_json::Value;

fn json(out: &str) -> Value {
    serde_json::from_str(out.trim()).unwrap_or_else(|e| panic!("not JSON ({e}): {out}"))
}

fn writer(env: &Env, name: &str) {
    env.ok(
        &env.dir("home"),
        "alice",
        &["member", "set", name, "writer", "--repo", REPO],
    );
}

#[test]
fn an_issue_is_opened_listed_edited_discussed_closed_and_reopened() {
    let env = start_with_repo_and_accounts(&["alice", "bob"]);
    writer(&env, "bob");
    let home = env.dir("home");
    let ok = |args: &[&str]| env.ok(&home, "alice", args);

    ok(&["label", "create", "Bug", "-c", "#d73a4a"]);
    ok(&["label", "create", "ui"]);
    let out = ok(&[
        "issue", "create", "-t", "Crash", "-b", "on start", "--type", "bug", "-l", "bug", "-a",
        "@me",
    ]);
    assert_eq!(out.trim(), "opened #1");

    let rows = cell_rows(&ok(&["issue", "list"]));
    assert_eq!(rows[1], ["#1", "open", "bug", "alice", "0", "Bug", "Crash"]);

    ok(&[
        "issue",
        "edit",
        "#1",
        "--title",
        "Crash on start",
        "--add-label",
        "ui",
        "--remove-label",
        "BUG",
        "--add-assignee",
        "bob",
        "--remove-assignee",
        "@me",
    ]);
    ok(&["issue", "comment", "1", "-b", "seen it"]);
    ok(&["issue", "comment", "1", "-b", "team note", "--internal"]);
    let out = ok(&["issue", "close", "1", "-r", "not planned", "-c", "later"]);
    assert_eq!(out.trim(), "closed #1");

    let shown = ok(&["issue", "view", "1"]);
    for wanted in [
        "#1 Crash on start",
        "closed bug by alice",
        "as not planned",
        "labels: ui",
        "assignees: bob",
        "on start",
        "seen it",
        "team note",
        "(internal)",
        "later",
        "alice assigned bob",
    ] {
        assert!(shown.contains(wanted), "{wanted}: {shown}");
    }

    assert_eq!(ok(&["issue", "list"]).trim(), "no issues");
    let closed = cell_rows(&ok(&["issue", "list", "--state", "closed", "-a", "bob"]));
    assert_eq!(closed[1][1], "closed");
    assert_eq!(ok(&["issue", "reopen", "1"]).trim(), "reopened #1");

    let err = env.fails(&home, "alice", &["issue", "edit", "1"]);
    assert!(err.contains("nothing to edit"), "{err}");
    let err = env.fails(
        &home,
        "alice",
        &["issue", "create", "-t", "x", "-l", "nope"],
    );
    assert!(err.contains("no label"), "{err}");
    assert_eq!(cell_rows(&ok(&["issue", "list", "-s", "all"])).len(), 2);
}

#[test]
fn a_list_follows_pages_up_to_its_limit() {
    let env = start();
    let home = env.dir("home");
    for n in 0..3 {
        env.ok(&home, "alice", &["issue", "create", "-t", &format!("t{n}")]);
    }
    let two = env.ok(&home, "alice", &["issue", "list", "-L", "2"]);
    assert_eq!(cell_rows(&two).len(), 3, "{two}");
    let all = json(&env.ok(&home, "alice", &["issue", "list", "-L", "200", "--json"]));
    assert_eq!(all["total"], 3);
    assert_eq!(all["issues"].as_array().unwrap().len(), 3);
}

#[test]
fn issues_and_labels_are_versioned_json() {
    let env = start();
    let home = env.dir("home");
    let ok = |args: &[&str]| json(&env.ok(&home, "alice", args));

    let label = ok(&["label", "create", "docs", "--json"]);
    assert_eq!(label["label"]["name"], "docs");
    let edited = ok(&["label", "edit", "docs", "-n", "Docs", "--json"]);
    assert_eq!(edited["label"]["name"], "Docs");
    assert_eq!(
        ok(&["label", "list", "--json"])["labels"][0]["color"],
        "ededed"
    );

    let made = ok(&["issue", "create", "-t", "a", "-l", "docs", "--json"]);
    assert_eq!(made["version"], 1);
    assert_eq!(made["issue"]["labels"][0]["name"], "Docs");
    let comment = ok(&["issue", "comment", "1", "-b", "hi", "--json"]);
    assert_eq!(comment["comment"]["body"], "hi");
    let view = ok(&["issue", "view", "1", "--json"]);
    assert_eq!(view["comments"][0]["body"], "hi");
    assert!(view["events"].is_array());
    let closed = ok(&["issue", "close", "1", "--json"]);
    assert_eq!(closed["issue"]["state_reason"], "completed");

    let err = env.fails(&home, "alice", &["label", "delete", "docs"]);
    assert!(err.contains("--yes"), "{err}");
    let gone = ok(&["label", "delete", "docs", "--yes", "--json"]);
    assert_eq!(gone["deleted"], "Docs");
}

#[test]
fn a_description_or_comment_cannot_pass_for_the_timeline() {
    let env = start();
    let home = env.dir("home");
    let forged = "text\nmallory commented (internal)\rbob closed\r\nend";
    env.ok(
        &home,
        "alice",
        &["issue", "create", "-t", "a", "-b", forged],
    );
    env.ok(&home, "alice", &["issue", "comment", "1", "-b", forged]);
    let shown = env.ok(&home, "alice", &["issue", "view", "1"]);
    assert!(!shown.contains('\r'), "{shown:?}");
    for wanted in ["mallory commented (internal)", "bob closed", "end"] {
        let lines: Vec<&str> = shown.lines().filter(|l| l.contains(wanted)).collect();
        assert_eq!(lines, vec![format!("    {wanted}"); 2], "{shown:?}");
    }
}

#[test]
fn a_partial_failure_names_the_changed_issue_in_json() {
    let env = start();
    let home = env.dir("home");
    let fails = |args: &[&str]| {
        let out = env.run(&home, "alice", args);
        assert!(!out.status.success(), "{args:?}: {out:?}");
        json(&String::from_utf8_lossy(&out.stdout))["error"].clone()
    };

    let err = fails(&["issue", "create", "-t", "a", "-a", "nobody", "--json"]);
    assert_eq!(err["issue"]["number"], 1, "{err}");
    let err = fails(&["issue", "close", "1", "-c", "", "--json"]);
    assert_eq!(err["issue"]["state"], "closed", "{err}");
    let err = fails(&["issue", "reopen", "1", "-c", "", "--json"]);
    assert_eq!(err["issue"]["state"], "open", "{err}");
    let err = fails(&[
        "issue",
        "edit",
        "1",
        "-t",
        "b",
        "--add-assignee",
        "nobody",
        "--json",
    ]);
    assert_eq!(err["issue"]["title"], "b", "{err}");
    let err = fails(&["issue", "edit", "1", "--add-assignee", "nobody", "--json"]);
    assert!(err["issue"].is_null(), "{err}");

    let out = env.fails(
        &home,
        "alice",
        &["issue", "create", "-t", "c", "-a", "nobody"],
    );
    assert!(out.contains("#2 was opened"), "{out}");
}

#[test]
fn a_sign_in_token_reaches_issues_and_a_token_without_the_permission_is_told() {
    let env = start_with_repo_and_accounts(&["alice"]);
    let home = env.dir("home");
    let login = env.run_stdin(
        &home,
        "alice",
        &["login", "alice", "--password-stdin"],
        "correct horse battery\n",
    );
    assert!(login.status.success());
    let out = env.ok(&home, "alice", &["issue", "create", "-t", "signed in"]);
    assert_eq!(out.trim(), "opened #1");

    let token = |permissions: &str, name: &str| {
        env.ok(
            &home,
            "alice",
            &["token", "create", name, "--permissions", permissions],
        )
        .trim()
        .to_string()
    };
    let with = |token: &str, args: &[&str]| {
        env.run_with_vars(&home, "alice", args, "UTC", &[("PYN_TOKEN", token)])
    };
    let none = token("contents:read", "none");
    for args in [
        &["issue", "list"][..],
        &["issue", "create", "-t", "no"],
        &["label", "create", "no"],
    ] {
        let out = with(&none, args);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?}");
        assert!(err.contains("access to issues"), "{args:?}: {err}");
    }
    let write = token("issues:write", "write");
    let out = with(&write, &["issue", "create", "-t", "by token"]);
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn a_server_without_issues_says_so() {
    let env = start_without_issues();
    let home = env.dir("home");
    for args in [
        &["issue", "list"][..],
        &["issue", "view", "1"],
        &["issue", "create", "-t", "x"],
        &["issue", "comment", "1", "-b", "x"],
        &["label", "list"],
    ] {
        let err = env.fails(&home, "alice", args);
        assert!(err.contains("does not have issues"), "{args:?}: {err}");
    }
    let out = env.run(&home, "alice", &["issue", "list", "--json"]);
    let doc = json(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(doc["error"]["code"], "issues_unsupported");
}
