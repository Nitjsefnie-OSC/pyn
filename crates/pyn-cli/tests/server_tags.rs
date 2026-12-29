//! Tags on a pyn server: published by `push`, brought down by `fetch`, and the server's own without the local store.

use crate::common;

use std::path::{Path, PathBuf};

use common::{Env, REPO, start};

fn clone_with(env: &Env, name: &str, extra: &[&str]) -> PathBuf {
    let ws = env.dir(name);
    let source = env.source(REPO);
    let mut args = vec!["clone"];
    args.extend(extra);
    args.extend([source.as_str(), ws.to_str().unwrap()]);
    env.ok(&env.dir("home"), "alice", &args);
    pyn_git::canonicalize(&ws).unwrap()
}

#[test]
fn a_workspace_without_the_local_store_tags_on_the_server() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one", None);
    let ws = clone_with(&env, "plain", &["--no-local-store"]);

    assert_eq!(env.ok(&ws, "alice", &["tag"]), "");
    let made = env.ok(&ws, "alice", &["tag", "rel/1.0", "-m", "first release"]);
    assert!(made.starts_with("tagged rel/1.0 at "), "{made}");
    env.ok(&ws, "alice", &["tag", "v2", "main"]);
    assert_eq!(env.ok(&ws, "alice", &["tag"]), "rel/1.0\nv2\n");
    assert_eq!(env.ok(&ws, "alice", &["tag", "-l", "rel/*"]), "rel/1.0\n");

    let again = env.fails(&ws, "alice", &["tag", "v2"]);
    assert!(again.contains("tag_exists"), "{again}");
    env.seed("alice", "Source/b.cpp", "bee", None);
    env.ok(&ws, "alice", &["update"]);
    let moved = env.ok(&ws, "alice", &["tag", "-f", "v2"]);
    assert!(moved.starts_with("tagged v2 at "), "{moved}");
    let bad = env.fails(&ws, "alice", &["tag", "bad name"]);
    assert!(bad.contains("invalid_tag_name"), "{bad}");

    let other = clone_with(&env, "other", &["--no-local-store"]);
    assert_eq!(
        env.ok(&other, "alice", &["tag"]),
        "rel/1.0\nv2\n",
        "tags are the repository's, not the workspace's"
    );
    let deleted = env.ok(&other, "alice", &["tag", "-d", "v2"]);
    assert!(deleted.starts_with("Deleted tag 'v2' (was "), "{deleted}");
    let missing = env.fails(&other, "alice", &["tag", "-d", "v2"]);
    assert!(missing.contains("tag_not_found"), "{missing}");
    assert_eq!(env.ok(&ws, "alice", &["tag"]), "rel/1.0\n");
}

/// Commits `text` and publishes it.
fn publish(env: &Env, ws: &Path, text: &str) {
    std::fs::write(ws.join("notes.txt"), text).unwrap();
    env.ok(ws, "alice", &["add", "notes.txt"]);
    env.ok(ws, "alice", &["commit", "-m", text]);
    env.ok(ws, "alice", &["push"]);
}

#[test]
fn a_tag_is_local_until_pushed_and_fetch_and_pull_bring_it_down() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one", None);
    let (ws, other) = (
        clone_with(&env, "local", &[]),
        clone_with(&env, "other", &[]),
    );
    publish(&env, &ws, "two");

    env.ok(&ws, "alice", &["tag", "light"]);
    env.ok(&ws, "alice", &["tag", "-a", "noted", "-m", "first release"]);
    env.ok(&other, "alice", &["fetch"]);
    assert_eq!(env.ok(&other, "alice", &["tag"]), "");

    let one = env.ok(&ws, "alice", &["push", "origin", "light"]);
    assert!(
        one.ends_with(" * [new tag]         light -> light\n"),
        "{one}"
    );
    let again = env.ok(&ws, "alice", &["push", "origin", "light"]);
    assert_eq!(again, "Everything up-to-date\n");
    let all = env.ok(&ws, "alice", &["push", "--tags"]);
    assert!(
        all.contains("noted -> noted") && !all.contains("light"),
        "{all}"
    );

    let pulled = env.ok(&other, "alice", &["pull"]);
    assert!(
        pulled.contains(" * [new tag]         light -> light"),
        "{pulled}"
    );
    assert_eq!(env.ok(&other, "alice", &["tag"]), "light\nnoted\n");
    let shown = env.ok(&other, "alice", &["show", "noted"]);
    assert!(
        shown.contains("tag noted") && shown.contains("first release"),
        "{shown}"
    );
    let cloned = clone_with(&env, "later", &[]);
    assert_eq!(env.ok(&cloned, "alice", &["tag"]), "light\nnoted\n");

    // Deleting on the server leaves every local tag, as in git.
    let gone = env.ok(&ws, "alice", &["push", "--delete", "origin", "light"]);
    assert!(gone.contains(" - [deleted]         light"), "{gone}");
    env.ok(&ws, "alice", &["push", "origin", ":refs/tags/noted"]);
    env.ok(&other, "alice", &["fetch"]);
    assert_eq!(env.ok(&other, "alice", &["tag"]), "light\nnoted\n");
    let missing = env.fails(&ws, "alice", &["push", "--delete", "origin", "light"]);
    assert!(missing.contains("remote ref does not exist"), "{missing}");
}

#[test]
fn a_pushed_tag_moves_only_with_force() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one", None);
    let (ws, other) = (
        clone_with(&env, "local", &[]),
        clone_with(&env, "other", &[]),
    );
    env.ok(&ws, "alice", &["tag", "v1"]);
    env.ok(&ws, "alice", &["push", "origin", "v1"]);
    env.ok(&other, "alice", &["fetch"]);
    let first = env.ok(&other, "alice", &["show", "--name-status", "v1"]);

    publish(&env, &ws, "two");
    env.ok(&ws, "alice", &["tag", "-f", "v1"]);
    env.ok(&ws, "alice", &["tag", "v2"]);
    let refused = env.fails(&ws, "alice", &["push", "--tags"]);
    assert!(
        refused.contains("! [rejected]        v1 -> v1 (already exists)"),
        "{refused}"
    );
    // The other tags go all the same.
    env.ok(&other, "alice", &["pull"]);
    assert_eq!(env.ok(&other, "alice", &["tag"]), "v1\nv2\n");

    let forced = env.ok(&ws, "alice", &["push", "--force", "origin", "v1"]);
    assert!(forced.contains("v1 -> v1 (forced update)"), "{forced}");
    // A fetch never moves a tag that is here.
    env.ok(&other, "alice", &["fetch"]);
    assert_eq!(
        env.ok(&other, "alice", &["show", "--name-status", "v1"]),
        first
    );
    let again = env.ok(&ws, "alice", &["push", "origin", "+v1"]);
    assert_eq!(again, "Everything up-to-date\n");
}

#[test]
fn a_tag_push_carries_no_commits_and_branches_are_not_forced_or_deleted_by_it() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one", None);
    let ws = clone_with(&env, "local", &[]);
    std::fs::write(ws.join("notes.txt"), "two").unwrap();
    env.ok(&ws, "alice", &["add", "notes.txt"]);
    env.ok(&ws, "alice", &["commit", "-m", "two"]);
    env.ok(&ws, "alice", &["tag", "v1"]);

    let unpublished = env.fails(&ws, "alice", &["push", "origin", "v1"]);
    assert!(
        unpublished.contains("the server does not have its commit"),
        "{unpublished}"
    );
    let forced = env.fails(&ws, "alice", &["push", "--force", "origin", "main", "v1"]);
    assert!(forced.contains("--force` moves tags"), "{forced}");
    // The branch goes first, so its commit is there for the tag.
    let both = env.ok(&ws, "alice", &["push", "origin", "v1", "main"]);
    assert!(both.contains(" * [new tag]         v1 -> v1"), "{both}");

    // A delete beside a push removes only what it names.
    env.ok(&ws, "alice", &["push", "origin", "main:side"]);
    env.ok(&ws, "alice", &["push", "origin", "main", ":side"]);
    env.ok(&ws, "alice", &["fetch"]);
    env.ok(&ws, "alice", &["push", "origin", "main"]);

    env.ok(&ws, "alice", &["tag", "main"]);
    let ambiguous = env.fails(&ws, "alice", &["push", "origin", "main"]);
    assert!(ambiguous.contains("matches more than one"), "{ambiguous}");
    env.ok(&ws, "alice", &["push", "origin", "refs/tags/main"]);
    let ambiguous = env.fails(&ws, "alice", &["push", "--delete", "origin", "main"]);
    assert!(ambiguous.contains("matches more than one"), "{ambiguous}");
}

#[test]
fn a_bare_destination_is_what_the_server_has_under_that_name() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one", None);
    let ws = clone_with(&env, "local", &[]);
    env.ok(&ws, "alice", &["tag", "v1"]);
    env.ok(&ws, "alice", &["push", "origin", "v1"]);
    publish(&env, &ws, "two");
    env.ok(&ws, "alice", &["push", "origin", "main:side"]);

    // A tag sent to a branch's name moves the branch.
    std::fs::write(ws.join("notes.txt"), "three").unwrap();
    env.ok(&ws, "alice", &["add", "notes.txt"]);
    env.ok(&ws, "alice", &["commit", "-m", "three"]);
    env.ok(&ws, "alice", &["tag", "v2"]);
    let branch = env.ok(&ws, "alice", &["push", "origin", "v2:side"]);
    assert!(branch.contains("v2 -> side"), "{branch}");
    assert_eq!(env.ok(&ws, "alice", &["tag"]), "v1\nv2\n");
    let gone = env.fails(
        &ws,
        "alice",
        &["push", "--delete", "origin", "refs/tags/side"],
    );
    assert!(gone.contains("remote ref does not exist"), "{gone}");

    // A branch sent to a tag's name is that tag.
    let taken = env.fails(&ws, "alice", &["push", "origin", "main:v1"]);
    assert!(taken.contains("main -> v1 (already exists)"), "{taken}");
    let moved = env.ok(&ws, "alice", &["push", "--force", "origin", "main:v1"]);
    assert!(moved.contains("v1 (forced update)"), "{moved}");

    // Under neither name, the source says which.
    let new = env.ok(&ws, "alice", &["push", "origin", "v2:other"]);
    assert!(new.contains("[new tag]         v2 -> other"), "{new}");
    let new = env.ok(&ws, "alice", &["push", "origin", "main:another"]);
    assert!(new.contains("[new branch]      main -> another"), "{new}");

    env.ok(&ws, "alice", &["tag", "-a", "noted", "-m", "note"]);
    let annotated = env.fails(&ws, "alice", &["push", "origin", "noted:side"]);
    assert!(annotated.contains("not a commit"), "{annotated}");

    env.ok(&ws, "alice", &["push", "origin", "v2:refs/tags/side"]);
    let both = env.fails(&ws, "alice", &["push", "origin", "main:side"]);
    assert!(both.contains("matches more than one"), "{both}");

    let older = env.ok(&ws, "alice", &["push", "origin", "HEAD~1:refs/tags/before"]);
    assert!(older.contains("HEAD~1 -> before"), "{older}");
}

#[test]
fn a_delete_asks_the_server_for_branches_and_is_matched_before_anything_is_sent() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one", None);
    let (ws, other) = (
        clone_with(&env, "local", &[]),
        clone_with(&env, "other", &[]),
    );
    env.ok(&ws, "alice", &["tag", "v1"]);
    env.ok(&ws, "alice", &["push", "origin", "v1"]);
    env.ok(&other, "alice", &["push", "origin", "main:refs/heads/v1"]);
    let ambiguous = env.fails(&ws, "alice", &["push", "--delete", "origin", "v1"]);
    assert!(ambiguous.contains("matches more than one"), "{ambiguous}");

    std::fs::write(ws.join("notes.txt"), "two").unwrap();
    env.ok(&ws, "alice", &["add", "notes.txt"]);
    env.ok(&ws, "alice", &["commit", "-m", "two"]);
    let typo = env.fails(&ws, "alice", &["push", "origin", "main", ":typo"]);
    assert!(typo.contains("remote ref does not exist"), "{typo}");
    let sent = env.ok(&ws, "alice", &["push", "origin", "main"]);
    assert!(sent.contains("main -> main"), "{sent}");
}

#[test]
fn a_tag_the_server_refuses_does_not_stop_the_others() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one", None);
    let ws = clone_with(&env, "local", &[]);
    let long = "b".repeat(205);
    env.ok(&ws, "alice", &["tag", &long]);
    env.ok(&ws, "alice", &["tag", "c"]);
    std::fs::write(ws.join("notes.txt"), "two").unwrap();
    env.ok(&ws, "alice", &["add", "notes.txt"]);
    env.ok(&ws, "alice", &["commit", "-m", "two"]);
    env.ok(&ws, "alice", &["tag", "a"]);

    let refused = env.fails(&ws, "alice", &["push", "--tags"]);
    assert!(
        refused.contains("a -> a (the server does not have"),
        "{refused}"
    );
    assert!(
        refused.contains(&format!("{long} -> {long} (")),
        "{refused}"
    );
    let again = env.ok(&ws, "alice", &["push", "origin", "c"]);
    assert_eq!(again, "Everything up-to-date\n");
}

#[test]
fn ls_log_and_show_read_at_a_server_tag() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one", None);
    let ws = clone_with(&env, "plain", &["--no-local-store"]);
    env.ok(&ws, "alice", &["tag", "v1"]);
    env.seed("alice", "Source/a.cpp", "two", Some(1));
    env.seed("alice", "Source/b.cpp", "bee", None);

    let ls = env.ok(&ws, "alice", &["ls", "Source", "--ref", "v1"]);
    assert!(ls.contains("a.cpp") && !ls.contains("b.cpp"), "{ls}");
    assert_eq!(env.ok(&ws, "alice", &["show", "v1:Source/a.cpp"]), "one");
    assert_eq!(env.ok(&ws, "alice", &["show", "main:Source/a.cpp"]), "two");
    let shown = env.ok(&ws, "alice", &["show", "--name-status", "v1"]);
    assert!(shown.ends_with("A\tSource/a.cpp\n"), "{shown}");

    let log = env.ok(&ws, "alice", &["log", "--ref", "v1"]);
    assert!(
        log.contains("Source/a.cpp") && !log.contains("b.cpp"),
        "{log}"
    );
    let commits = env.ok(&ws, "alice", &["log", "--commits", "--ref", "v1"]);
    assert_eq!(
        commits.lines().count(),
        2,
        "a header and the tagged commit: {commits}"
    );
    let all = env.ok(&ws, "alice", &["log", "--commits"]);
    assert_eq!(all.lines().count(), 4, "{all}");

    let missing = env.fails(&ws, "alice", &["ls", "--ref", "nope"]);
    assert!(missing.contains("nope"), "{missing}");
}

fn names(env: &Env, ws: &Path, what: &str) -> Vec<String> {
    env.ok(ws, "alice", &["fetch"]);
    let args: &[&str] = match what {
        "tags" => &["tag"],
        _ => &["branch", "-r"],
    };
    env.ok(ws, "alice", args)
        .lines()
        .map(|l| l.trim().trim_start_matches("origin/").to_string())
        .collect()
}

#[test]
fn a_short_name_with_a_prefix_can_mean_the_whole_name_and_is_refused_when_both_exist() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one", None);
    let ws = clone_with(&env, "local", &[]);
    env.ok(&ws, "alice", &["tag", "v1"]);
    env.ok(&ws, "alice", &["push", "origin", "v1"]);

    // Only the literal branches exist, so the short names are those.
    env.ok(&ws, "alice", &["push", "origin", "main:refs/heads/heads/x"]);
    env.ok(&ws, "alice", &["push", "origin", "main:refs/heads/tags/w"]);
    env.ok(&ws, "alice", &["push", "origin", "main:heads/x"]);
    assert!(!names(&env, &ws, "branches").contains(&"x".to_string()));
    env.ok(&ws, "alice", &["push", "--delete", "origin", "heads/x"]);
    env.ok(&ws, "alice", &["push", "origin", ":tags/w"]);
    assert_eq!(names(&env, &ws, "branches"), ["main"]);

    for branch in ["heads/x", "x", "tags/v1"] {
        let to = format!("main:refs/heads/{branch}");
        env.ok(&ws, "alice", &["push", "origin", &to]);
    }
    for args in [
        &["push", "--delete", "origin", "heads/x"][..],
        &["push", "--delete", "origin", "tags/v1"],
        &["push", "origin", "main:heads/x"],
        &["push", "origin", "main:tags/v1"],
    ] {
        let err = env.fails(&ws, "alice", args);
        assert!(err.contains("matches more than one"), "{args:?}: {err}");
    }
    env.ok(&ws, "alice", &["branch", "tags/v1"]);
    let err = env.fails(&ws, "alice", &["push", "origin", "tags/v1"]);
    assert!(
        err.contains("src refspec tags/v1 matches more than one"),
        "{err}"
    );
    assert_eq!(names(&env, &ws, "tags"), ["v1"]);
    assert_eq!(names(&env, &ws, "branches").len(), 4);
}

#[test]
fn a_ref_outside_branches_and_tags_is_neither_made_nor_deleted() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one", None);
    let ws = clone_with(&env, "local", &[]);
    env.ok(
        &ws,
        "alice",
        &["push", "origin", "main:refs/heads/refs/tag/v9"],
    );
    for args in [
        &["push", "origin", "main:refs/tag/v8"][..],
        &["push", "origin", ":refs/tag/v9"],
        &["push", "--delete", "origin", "refs/tag/v9"],
    ] {
        let err = env.fails(&ws, "alice", args);
        assert!(
            err.contains("only refs/heads/ and refs/tags/"),
            "{args:?}: {err}"
        );
    }
    assert_eq!(names(&env, &ws, "branches"), ["main", "refs/tag/v9"]);
}

#[test]
fn a_delete_the_server_refuses_does_not_stop_the_others() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one", None);
    let ws = clone_with(&env, "local", &[]);
    env.ok(&ws, "alice", &["push", "origin", "main:side"]);
    env.ok(&ws, "alice", &["tag", "v1"]);
    env.ok(&ws, "alice", &["push", "origin", "v1"]);

    let out = env.run(
        &ws,
        "alice",
        &["push", "--delete", "origin", "main", "side", "v1"],
    );
    assert_eq!(out.status.code(), Some(1));
    let (said, err) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(said.contains("side") && said.contains("v1"), "{said}");
    assert!(err.contains("[remote rejected] main ("), "{err}");
    assert_eq!(names(&env, &ws, "branches"), ["main"]);
}
