//! `pyn pr` on a pyn server.

use crate::common;

use std::path::PathBuf;

use common::{Env, REPO, cell_rows, start, start_with_repo_and_accounts};

fn clone(env: &Env, name: &str) -> PathBuf {
    let ws = env.dir(name);
    env.ok(
        &env.dir("home"),
        "alice",
        &[
            "clone",
            "--no-local-store",
            &env.source(REPO),
            ws.to_str().unwrap(),
        ],
    );
    pyn_git::canonicalize(&ws).unwrap()
}

#[test]
fn a_pull_request_is_opened_listed_discussed_and_merged() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one", None);
    let ws = clone(&env, "ws");
    env.ok(&ws, "alice", &["switch", "-c", "feature"]);
    std::fs::write(ws.join("Source/b.cpp"), "new").unwrap();
    env.ok(&ws, "alice", &["commit", "Source/b.cpp", "-m", "add b"]);

    let out = env.ok(
        &ws,
        "alice",
        &["pr", "create", "--title", "Add b", "--body", "why not"],
    );
    assert_eq!(out.trim(), "opened !1 feature -> main");
    let err = env.fails(&ws, "alice", &["pr", "create", "--title", "Again"]);
    assert!(err.contains("pull_request_exists"), "{err}");

    let listed = env.ok(&ws, "alice", &["pr", "list"]);
    let rows = cell_rows(&listed);
    assert_eq!(
        rows[0],
        ["NUMBER", "STATE", "AUTHOR", "COMMENTS", "BRANCHES", "TITLE"]
    );
    assert_eq!(
        rows[1],
        ["!1", "open", "alice", "0", "feature -> main", "Add b"]
    );

    env.ok(&ws, "bob", &["pr", "comment", "1", "--body", "looks good"]);
    let shown = env.ok(&ws, "alice", &["pr", "show", "!1", "--commits"]);
    assert!(shown.contains("!1 Add b"), "{shown}");
    assert!(
        shown.contains("open by alice: feature into main"),
        "{shown}"
    );
    assert!(
        shown.contains("1 commits, 1 files changed, +1 -0"),
        "{shown}"
    );
    assert!(shown.contains("can be merged by fast-forward"), "{shown}");
    assert!(shown.contains("why not"), "{shown}");
    assert!(shown.contains("add b"), "{shown}");
    assert!(
        shown.contains("bob commented") && shown.contains("looks good"),
        "{shown}"
    );
    assert_eq!(cell_rows(&env.ok(&ws, "alice", &["pr", "list"]))[1][3], "1");

    env.ok(&ws, "alice", &["pr", "close", "1"]);
    assert_eq!(
        env.ok(&ws, "alice", &["pr", "list"]).trim(),
        "no pull requests"
    );
    let closed = env.ok(&ws, "alice", &["pr", "list", "--state", "closed"]);
    assert_eq!(cell_rows(&closed)[1][1], "closed");
    env.ok(&ws, "alice", &["pr", "reopen", "1"]);

    let merged = env.ok(&ws, "alice", &["pr", "merge", "1"]);
    assert!(merged.starts_with("merged !1 into main as "), "{merged}");
    let main = clone(&env, "main-ws");
    assert!(main.join("Source/b.cpp").exists());
    let again = env.fails(&ws, "alice", &["pr", "merge", "1"]);
    assert!(again.contains("pull_request_not_open"), "{again}");
    let all = env.ok(&ws, "alice", &["pr", "list", "--state", "all"]);
    assert_eq!(cell_rows(&all)[1][1], "merged");
    let err = env.fails(&ws, "alice", &["pr", "list", "--state", "weird"]);
    assert!(err.contains("unknown state"), "{err}");
}

#[test]
fn a_pull_request_is_reviewed_on_lines_and_merges_once_the_rule_is_met() {
    let env = start_with_repo_and_accounts(&["alice", "bob"]);
    env.ok(
        &env.dir("home"),
        "alice",
        &["member", "set", "bob", "writer", "--repo", "alice/game"],
    );
    env.seed("alice", "Source/a.cpp", "one\ntwo\n", None);
    let ws = clone(&env, "ws");
    env.ok(&ws, "alice", &["switch", "-c", "feature"]);
    std::fs::write(ws.join("Source/a.cpp"), "one\nTWO\n").unwrap();
    env.ok(&ws, "alice", &["commit", "Source/a.cpp", "-m", "shout"]);
    env.ok(&ws, "alice", &["pr", "create", "--title", "Shout"]);

    let rule = env.ok(
        &ws,
        "alice",
        &["pr", "rule", "--approvals", "1", "--block-on-changes", "on"],
    );
    assert!(rule.contains("required approvals      1"), "{rule}");
    assert!(rule.contains("block on changes        on"), "{rule}");
    let err = env.fails(&ws, "alice", &["pr", "rule", "--dismiss-stale", "maybe"]);
    assert!(err.contains("on or off"), "{err}");

    let listed = env.ok(&ws, "alice", &["pr", "candidates", "1"]);
    let rows = cell_rows(&listed);
    assert_eq!(rows.len(), 2, "{listed}");
    assert_eq!(rows[0], ["USER", "NAME"]);
    assert_eq!(rows[1][0], "bob");
    let none = env.ok(&ws, "alice", &["pr", "candidates", "1", "--search", "zed"]);
    assert_eq!(none.trim(), "nobody to ask");
    let err = env.fails(&ws, "alice", &["pr", "candidates", "1", "--team", "art"]);
    assert!(err.contains("team_not_found"), "{err}");
    let out = env.ok(&ws, "alice", &["pr", "reviewers", "1", "bob"]);
    assert_eq!(out.trim(), "review requested on !1 from bob");
    let shown = env.ok(&ws, "alice", &["pr", "show", "1"]);
    assert!(shown.contains("review requested from bob"), "{shown}");
    assert!(
        shown.contains("merge blocked: more approvals are required"),
        "{shown}"
    );

    let out = env.ok(
        &ws,
        "bob",
        &[
            "pr",
            "comment",
            "1",
            "--path",
            "Source/a.cpp",
            "--line",
            "2",
            "--body",
            "too loud",
        ],
    );
    assert!(
        out.starts_with("commented on !1 Source/a.cpp:2 (thread "),
        "{out}"
    );
    let thread: String = out
        .trim()
        .trim_end_matches(')')
        .rsplit(' ')
        .next()
        .unwrap()
        .to_string();
    env.ok(
        &ws,
        "alice",
        &[
            "pr",
            "comment",
            "1",
            "--reply",
            &thread,
            "--body",
            "on purpose",
        ],
    );
    env.ok(
        &ws,
        "bob",
        &[
            "pr",
            "review",
            "1",
            "--request-changes",
            "--body",
            "lower it",
        ],
    );
    let err = env.fails(&ws, "alice", &["pr", "merge", "1"]);
    assert!(err.contains("pull_changes_requested"), "{err}");

    let threads = env.ok(&ws, "alice", &["pr", "threads", "1"]);
    assert!(
        threads.contains(&format!("thread {thread} on Source/a.cpp:2")),
        "{threads}"
    );
    assert!(
        threads.contains("too loud") && threads.contains("on purpose"),
        "{threads}"
    );
    env.ok(&ws, "alice", &["pr", "resolve", "1", &thread]);
    assert!(
        env.ok(&ws, "alice", &["pr", "threads", "1"])
            .contains("resolved")
    );

    let out = env.ok(&ws, "bob", &["pr", "review", "1", "--approve"]);
    assert!(out.starts_with("approved !1 at "), "{out}");
    let reviews = env.ok(&ws, "alice", &["pr", "reviews", "1"]);
    let rows = cell_rows(&reviews);
    assert_eq!(rows[0], ["ID", "REVIEW", "COMMIT", "SUBMITTED", "REVIEWER"]);
    assert_eq!(
        rows[1..]
            .iter()
            .map(|r| (r[1].as_str(), r[4].as_str()))
            .collect::<Vec<_>>(),
        [("requested changes", "bob"), ("approved", "bob")]
    );
    let shown = env.ok(&ws, "alice", &["pr", "show", "1"]);
    assert!(shown.contains("approvals: 1 of 1 required"), "{shown}");
    assert!(shown.contains("bob requested changes"), "{shown}");
    assert!(!shown.contains("merge blocked"), "{shown}");

    let merged = env.ok(&ws, "alice", &["pr", "merge", "1"]);
    assert!(merged.starts_with("merged !1 into main"), "{merged}");
}

#[test]
fn other_peoples_locks_block_the_merge_until_they_are_removed() {
    let env = start_with_repo_and_accounts(&["alice", "bob"]);
    env.ok(
        &env.dir("home"),
        "alice",
        &["member", "set", "bob", "writer", "--repo", "alice/game"],
    );
    env.seed("alice", "Content/m.umap", "map", None);
    let ws = clone(&env, "ws");
    env.ok(&ws, "alice", &["switch", "-c", "feature"]);
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    std::fs::write(ws.join("Content/m.umap"), "map by alice").unwrap();
    env.ok(&ws, "alice", &["commit", "Content/m.umap", "-m", "map"]);
    env.ok(&ws, "alice", &["pr", "create", "--title", "Map"]);
    let main = clone(&env, "main-ws");
    env.ok(&main, "bob", &["lock", "Content/m.umap"]);

    let shown = env.ok(&ws, "alice", &["pr", "show", "1"]);
    assert!(
        shown.contains(
            "locked by others on changed paths blocks the merge (you may remove them first"
        ),
        "{shown}"
    );
    let mine = env.ok(&main, "bob", &["pr", "show", "1"]);
    assert!(mine.contains("locked by you on changed paths"), "{mine}");

    let err = env.fails(&ws, "alice", &["pr", "merge", "1"]);
    assert!(
        err.contains("bob") && err.contains("Content/m.umap"),
        "{err}"
    );
    let listed = env.ok(&ws, "alice", &["pr", "list"]);
    assert_eq!(cell_rows(&listed)[1][1], "open", "nothing was merged");

    env.ok(
        &ws,
        "alice",
        &[
            "unlock",
            "--force",
            "Content/m.umap",
            "--reason",
            "merging the map",
        ],
    );
    let merged = env.ok(&ws, "alice", &["pr", "merge", "1"]);
    assert!(merged.starts_with("merged !1 into main as "), "{merged}");
    let locks = env.ok(&main, "bob", &["locks"]);
    assert!(
        !locks.contains("Content/m.umap"),
        "the lock was removed first: {locks}"
    );
}

#[test]
fn a_draft_is_edited_made_ready_and_merged() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one", None);
    let ws = clone(&env, "ws");
    env.ok(&ws, "alice", &["switch", "-c", "feature"]);
    std::fs::write(ws.join("Source/b.cpp"), "new").unwrap();
    env.ok(&ws, "alice", &["commit", "Source/b.cpp", "-m", "add b"]);
    env.ok(&ws, "alice", &["pr", "create", "--title", "Wip", "--draft"]);

    let err = env.fails(&ws, "alice", &["pr", "merge", "1"]);
    assert!(
        err.contains("pull_request_draft") && err.contains("pyn pr ready 1"),
        "{err}"
    );
    let err = env.fails(&ws, "alice", &["pr", "edit", "1"]);
    assert!(err.contains("nothing to edit"), "{err}");

    let body = ws.join("body.md");
    std::fs::write(&body, "the why\n").unwrap();
    let out = env.ok(
        &ws,
        "alice",
        &[
            "pr",
            "edit",
            "1",
            "--title",
            "Add b",
            "-F",
            body.to_str().unwrap(),
        ],
    );
    assert_eq!(out.trim(), "edited !1");
    let shown = env.ok(&ws, "alice", &["pr", "show", "1"]);
    assert!(shown.contains("!1 Add b"), "{shown}");
    assert!(shown.contains("draft by alice"), "{shown}");
    assert!(shown.contains("the why"), "{shown}");

    let out = env.ok(&ws, "alice", &["pr", "ready", "1"]);
    assert_eq!(out.trim(), "!1 is ready for review");
    assert_eq!(
        cell_rows(&env.ok(&ws, "alice", &["pr", "list"]))[1][1],
        "open"
    );
    let out = env.ok(&ws, "alice", &["pr", "ready", "1", "--undo"]);
    assert_eq!(out.trim(), "!1 is a draft");
    assert_eq!(
        cell_rows(&env.ok(&ws, "alice", &["pr", "list"]))[1][1],
        "draft"
    );
    env.ok(&ws, "alice", &["pr", "ready", "1"]);

    let merged = env.ok(&ws, "alice", &["pr", "merge", "1"]);
    assert!(merged.starts_with("merged !1 into main"), "{merged}");
}
