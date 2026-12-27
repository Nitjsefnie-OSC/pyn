//! `pyn tag` in a workspace with `local_store` on, against a real server. Real git reads the store as an oracle
//! for semantics only.

use crate::common;

use std::path::{Path, PathBuf};
use std::process::Command;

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

fn git(ws: &Path, args: &[&str]) -> String {
    let out = Command::new(crate::gitsrv::program("git"))
        .arg("--git-dir")
        .arg(ws.join(".pyn/local_only/store"))
        .args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn commit_local(env: &Env, ws: &Path, path: &str, text: &str, message: &str) {
    std::fs::write(ws.join(path), text).unwrap();
    env.ok(ws, "alice", &["add", path]);
    env.ok(ws, "alice", &["commit", "-m", message]);
}

fn seeded() -> (Env, PathBuf) {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one", None);
    let ws = clone_with(&env, "ws", &["--local-store"]);
    (env, ws)
}

#[test]
fn lightweight_and_annotated_tags_are_created_listed_and_deleted() {
    let (env, ws) = seeded();
    commit_local(&env, &ws, "Source/a.cpp", "two", "first local");
    let head = git(&ws, &["rev-parse", "refs/heads/main"]);

    env.ok(&ws, "alice", &["tag", "light"]);
    env.ok(&ws, "alice", &["tag", "-m", "release one", "note"]);
    assert_eq!(git(&ws, &["rev-parse", "refs/tags/light"]), head);
    assert_eq!(git(&ws, &["cat-file", "-t", "refs/tags/light"]), "commit");
    assert_eq!(git(&ws, &["cat-file", "-t", "refs/tags/note"]), "tag");
    assert_eq!(git(&ws, &["rev-parse", "refs/tags/note^{commit}"]), head);
    assert!(
        git(&ws, &["cat-file", "-p", "refs/tags/note"]).ends_with("release one"),
        "annotated message stored"
    );

    assert_eq!(env.ok(&ws, "alice", &["tag"]), "light\nnote\n");
    assert_eq!(env.ok(&ws, "alice", &["tag", "-l", "n*"]), "note\n");

    let gone = env.ok(&ws, "alice", &["tag", "-d", "light"]);
    assert!(gone.starts_with("Deleted tag 'light' (was "), "{gone}");
    assert_eq!(env.ok(&ws, "alice", &["tag"]), "note\n");
    env.fails(&ws, "alice", &["tag", "-d", "light"]);
}

#[test]
fn a_tag_can_name_an_older_commit_and_is_not_replaced_without_force() {
    let (env, ws) = seeded();
    commit_local(&env, &ws, "Source/a.cpp", "two", "first local");
    let published = git(&ws, &["rev-parse", "refs/heads/main~1"]);
    env.ok(&ws, "alice", &["tag", "base", "HEAD~1"]);
    assert_eq!(git(&ws, &["rev-parse", "refs/tags/base"]), published);

    let err = env.fails(&ws, "alice", &["tag", "base"]);
    assert!(err.contains("already exists"), "{err}");
    let updated = env.ok(&ws, "alice", &["tag", "-f", "base"]);
    assert!(updated.starts_with("Updated tag 'base'"), "{updated}");
    assert_ne!(git(&ws, &["rev-parse", "refs/tags/base"]), published);

    env.ok(&ws, "alice", &["tag", "again", "base"]);
    env.fails(&ws, "alice", &["tag", "bad name"]);
    env.fails(&ws, "alice", &["tag", "-s", "-m", "x", "signed"]);
}

#[test]
fn show_resolves_a_tag_and_an_annotated_tag_shows_its_message_first() {
    let (env, ws) = seeded();
    commit_local(&env, &ws, "Source/a.cpp", "two", "first local");
    env.ok(&ws, "alice", &["tag", "light"]);
    env.ok(&ws, "alice", &["tag", "-m", "release one", "note", "HEAD"]);
    env.ok(&ws, "alice", &["tag", "old", "HEAD~1"]);

    let plain = env.ok(&ws, "alice", &["show", "light"]);
    assert!(plain.starts_with("commit "), "{plain}");
    assert!(plain.contains("first local"), "{plain}");

    let shown = env.ok(&ws, "alice", &["show", "note"]);
    assert!(
        shown.starts_with(&format!(
            "tag note\nTagger: alice <{}>\nDate:   ",
            env.commit_email("alice")
        )),
        "{shown}"
    );
    let (tag, commit) = shown.split_once("\n\nrelease one\n\n").expect(&shown);
    assert!(tag.starts_with("tag note"), "{tag}");
    assert!(commit.starts_with("commit "), "{commit}");
    assert!(commit.contains("first local"), "{commit}");

    let steps = env.ok(&ws, "alice", &["show", "note~1"]);
    assert!(steps.starts_with("commit "), "{steps}");
    let published = env.ok(&ws, "alice", &["show", "old"]);
    assert!(published.starts_with("commit "), "{published}");
    assert!(!published.contains("first local"), "{published}");
}

#[test]
fn diff_resolves_tag_names() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["tag", "v1", "HEAD"]);
    commit_local(&env, &ws, "Source/a.cpp", "two", "first local");
    env.ok(&ws, "alice", &["tag", "v2"]);
    let by_tag = env.ok(&ws, "alice", &["diff", "v1", "--", "Source/a.cpp"]);
    assert!(
        by_tag.contains("-one") && by_tag.contains("+two"),
        "{by_tag}"
    );
}

#[test]
fn tags_are_not_pushed_and_survive_a_push() {
    let (env, ws) = seeded();
    commit_local(&env, &ws, "Source/a.cpp", "two", "first local");
    env.ok(&ws, "alice", &["tag", "keep"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(env.ok(&ws, "alice", &["tag"]), "keep\n");
}

fn published(env: &Env, path: &str, text: &str, message: &str) {
    let dir = env.dir("seed");
    let file = dir.join("upload");
    std::fs::write(&file, text).unwrap();
    env.ok(
        &dir,
        "alice",
        &[
            "commit",
            path,
            "--file",
            file.to_str().unwrap(),
            "-m",
            message,
        ],
    );
}

fn subjects(env: &Env, ws: &Path, args: &[&str]) -> String {
    let mut all = vec!["log", "--format=%s"];
    all.extend(args);
    env.ok(ws, "alice", &all)
}

/// Three published commits (one, two, three) tagged `v1` (first) and `v2` (second), and a tag `Source` on the first.
fn three() -> (Env, PathBuf) {
    let env = start();
    published(&env, "Source/a.cpp", "a", "one");
    published(&env, "Source/b.cpp", "b", "two");
    published(&env, "Docs/c.md", "c", "three");
    let ws = clone_with(&env, "ws", &["--local-store"]);
    env.ok(&ws, "alice", &["tag", "v1", "HEAD~2"]);
    env.ok(&ws, "alice", &["tag", "-m", "second", "v2", "HEAD~1"]);
    env.ok(&ws, "alice", &["tag", "Source", "HEAD~2"]);
    (env, ws)
}

#[test]
fn log_takes_tag_names_as_revisions_and_in_ranges() {
    let (env, ws) = three();
    assert_eq!(subjects(&env, &ws, &["v2"]), "two\none\n");
    assert_eq!(subjects(&env, &ws, &["v2~1"]), "one\n");
    assert_eq!(subjects(&env, &ws, &["v2^"]), "one\n");
    assert_eq!(subjects(&env, &ws, &["v1..HEAD"]), "three\ntwo\n");
    assert_eq!(subjects(&env, &ws, &["v1..v2"]), "two\n");
    assert_eq!(subjects(&env, &ws, &["v1.."]), "three\ntwo\n");
    assert_eq!(subjects(&env, &ws, &["..v2"]), "");
    assert_eq!(subjects(&env, &ws, &["^v1", "HEAD"]), "three\ntwo\n");
    assert_eq!(subjects(&env, &ws, &["v2", "--", "Source/a.cpp"]), "one\n");
}

#[test]
fn a_path_named_like_a_tag_stays_a_path_unless_dashes_say_otherwise() {
    let (env, ws) = three();
    assert_eq!(subjects(&env, &ws, &["Source"]), "two\none\n");
    assert_eq!(subjects(&env, &ws, &["Source", "--", "Source"]), "one\n");
}

#[test]
fn a_tag_on_an_unpublished_commit_is_refused_by_log_with_a_reason() {
    let (env, ws) = three();
    commit_local(&env, &ws, "Source/a.cpp", "local", "local work");
    env.ok(&ws, "alice", &["tag", "mine"]);
    let err = env.fails(&ws, "alice", &["log", "mine"]);
    assert!(
        err.contains("'mine' names an unpublished local commit"),
        "{err}"
    );
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(
        subjects(&env, &ws, &["mine"]),
        "local work\nthree\ntwo\none\n"
    );
}

/// Files (path, text, message) committed and pushed by a second workspace, which the first does not fetch.
fn push_from_another(env: &Env, files: &[(&str, &str, &str)]) {
    let other = clone_with(env, "other", &["--local-store"]);
    for (path, text, message) in files {
        commit_local(env, &other, path, text, message);
    }
    env.ok(&other, "alice", &["push"]);
}

fn diffed(env: &Env, ws: &Path, args: &[&str]) -> String {
    env.ok(ws, "alice", &[&["diff"], args].concat())
}

// What git 2.56 prints on an equal repository, recorded by hand.
#[test]
fn diff_reads_a_remote_tracking_name_at_the_fetched_tip() {
    let env = start();
    published(&env, "Source/a.cpp", "a\n", "one");
    published(&env, "Source/b.cpp", "b\n", "two");
    let ws = clone_with(&env, "ws", &["--local-store"]);
    commit_local(&env, &ws, "Source/a.cpp", "mine\n", "mine");
    push_from_another(&env, &[("Source/c.cpp", "c\n", "theirs")]);

    let forward = "diff --git a/Source/a.cpp b/Source/a.cpp\nindex f8625e4..0a6527e 100644\n\
                   --- a/Source/a.cpp\n+++ b/Source/a.cpp\n@@ -1 +1 @@\n-a\n+mine\n";
    let back = "diff --git a/Source/a.cpp b/Source/a.cpp\nindex 0a6527e..f8625e4 100644\n\
                --- a/Source/a.cpp\n+++ b/Source/a.cpp\n@@ -1 +1 @@\n-mine\n+a\n";
    let added = "diff --git a/Source/b.cpp b/Source/b.cpp\nnew file mode 100644\n\
                 index 0000000..9b69d30\n--- /dev/null\n+++ b/Source/b.cpp\n@@ -0,0 +1 @@\n+b\n";
    let table: [(&[&str], &str); 6] = [
        (&["origin/main"], forward),
        (&["origin/main..HEAD"], forward),
        (&["HEAD", "origin/main"], back),
        (&["HEAD..origin/main"], back),
        (&["origin/main~1", "--", "Source/b.cpp"], added),
        (
            &["--name-status", "origin/main^", "HEAD"],
            "M\tSource/a.cpp\nA\tSource/b.cpp\n",
        ),
    ];
    for (args, printed) in table {
        assert_eq!(diffed(&env, &ws, args), printed, "{args:?}");
    }
}

#[test]
fn a_tag_named_like_a_remote_tracking_branch_is_read_first() {
    let env = start();
    published(&env, "Source/a.cpp", "a\n", "one");
    published(&env, "Source/b.cpp", "b\n", "two");
    let ws = clone_with(&env, "ws", &["--local-store"]);
    env.ok(&ws, "alice", &["tag", "origin/main", "HEAD~1"]);
    let read = || {
        [
            subjects(&env, &ws, &["origin/main"]),
            env.ok(&ws, "alice", &["show", "-s", "--format=%s", "origin/main"]),
            diffed(&env, &ws, &["--name-only", "origin/main", "HEAD"]),
        ]
    };
    assert_eq!(read(), ["one\n", "one\n", "Source/b.cpp\n"]);
    env.ok(&ws, "alice", &["tag", "-d", "origin/main"]);
    assert_eq!(read(), ["two\none\n", "two\n", ""]);
}

#[test]
fn a_path_named_like_a_remote_tracking_branch_stays_a_path() {
    let env = start();
    published(&env, "Source/a.cpp", "a\n", "one");
    published(&env, "origin/main", "x\n", "two");
    published(&env, "origin/old/f.txt", "f\n", "three");
    let ws = clone_with(&env, "ws", &["--local-store"]);
    commit_local(&env, &ws, "Source/a.cpp", "mine\n", "mine");

    std::fs::write(ws.join("origin/main"), "y\n").unwrap();
    assert_eq!(
        diffed(&env, &ws, &["--name-only", "origin/main"]),
        "origin/main\n"
    );
    assert_eq!(subjects(&env, &ws, &["origin/main"]), "two\n");
    assert_eq!(
        diffed(&env, &ws.join("Source"), &["--name-only", "origin/main"]),
        "Source/a.cpp\norigin/main\n",
        "no such path in this folder"
    );

    std::fs::write(ws.join("origin/new"), "n\n").unwrap();
    env.ok(&ws, "alice", &["add", "origin/new"]);
    std::fs::remove_dir_all(ws.join("origin")).unwrap();
    for args in [&["origin/main"][..], &["--", "origin/main"]] {
        let gone = diffed(&env, &ws, &[&["--name-status"], args].concat());
        assert_eq!(gone, "D\torigin/main\n", "{args:?}");
        assert_eq!(subjects(&env, &ws, args), "two\n", "{args:?}");
    }
    for (path, gone) in [
        ("origin/old", "D\torigin/old/f.txt\n"),
        ("origin/new", "D\torigin/new\n"),
    ] {
        assert_eq!(diffed(&env, &ws, &["--name-status", path]), gone);
    }
    assert_eq!(
        diffed(&env, &ws, &["--name-only", "origin/main..HEAD"]),
        "Source/a.cpp\n"
    );
    assert_eq!(
        subjects(&env, &ws, &["origin/main", "--", "Source/a.cpp"]),
        "one\n"
    );
}

#[test]
fn diff_refuses_an_origin_name_that_was_never_fetched() {
    let (env, ws) = seeded();
    let bare = clone_with(&env, "bare", &["--no-local-store"]);
    let table: [(&Path, &[&str], &str); 6] = [
        (&ws, &["origin/nope"], "origin/nope"),
        (&ws, &["HEAD", "origin/nope"], "origin/nope"),
        (&ws, &["origin/nope..HEAD"], "origin/nope..HEAD"),
        (&ws, &["HEAD..origin/nope~1"], "HEAD..origin/nope~1"),
        (&bare, &["origin/main"], "origin/main"),
        (&bare, &["HEAD", "origin/main"], "origin/main"),
    ];
    for (at, args, named) in table {
        let out = env.run(at, "alice", &[&["diff"], args].concat());
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(128), "{args:?}: {err}");
        assert!(out.stdout.is_empty(), "{args:?}");
        let why = format!("fatal: ambiguous argument '{named}': unknown revision or path");
        assert!(err.starts_with(&why), "{args:?}: {err}");
    }
    for args in [&["nope"][..], &["--", "origin/nope"]] {
        assert_eq!(diffed(&env, &ws, args), "", "{args:?}");
    }
}

// The subjects are git's.
#[test]
fn a_merge_records_a_remote_tracking_name_as_a_branch_and_with_steps_as_a_commit() {
    let (env, ws) = seeded();
    commit_local(&env, &ws, "Source/a.cpp", "mine", "mine");
    let theirs = [("Source/c.cpp", "c", "t1"), ("Source/d.cpp", "d", "t2")];
    push_from_another(&env, &theirs);
    env.ok(&ws, "alice", &["fetch"]);
    for (name, subject) in [
        ("origin/main~1", "Merge commit 'origin/main~1'\n"),
        (
            "origin/main",
            "Merge remote-tracking branch 'origin/main'\n",
        ),
    ] {
        env.ok(&ws, "alice", &["merge", name]);
        assert_eq!(subjects(&env, &ws, &["-n", "1", "HEAD"]), subject);
    }
}
