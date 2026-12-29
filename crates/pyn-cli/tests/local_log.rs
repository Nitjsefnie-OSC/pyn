//! `pyn log` on a pyn home with a local store lists the unpublished commits, marked `local`, above the server's revisions.

use crate::common;

use std::path::PathBuf;

use common::{Env, REPO, start};

fn seeded() -> (Env, PathBuf) {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one", None);
    env.seed("alice", "Content/m.umap", "map", None);
    let ws = cloned(&env);
    (env, ws)
}

fn cloned(env: &Env) -> PathBuf {
    let ws = env.dir("ws");
    let source = env.source(REPO);
    env.ok(
        &env.dir("home"),
        "alice",
        &[
            "clone",
            "--local-store",
            source.as_str(),
            ws.to_str().unwrap(),
        ],
    );
    pyn_git::canonicalize(&ws).unwrap()
}

fn commit(env: &Env, ws: &std::path::Path, path: &str, text: &str, message: &str) {
    std::fs::write(ws.join(path), text).unwrap();
    env.ok(ws, "alice", &["add", path]);
    env.ok(ws, "alice", &["commit", "-m", message]);
}

/// The `REV` cell of a `pyn log` row.
fn rev(line: &str) -> &str {
    line.split_whitespace().nth(1).unwrap_or_default()
}

fn line_of(out: &str, needle: &str) -> usize {
    out.lines()
        .position(|l| l.contains(needle))
        .unwrap_or_else(|| panic!("{needle} missing from\n{out}"))
}

#[test]
fn log_lists_local_commits_newest_first_above_the_server_revisions() {
    let (env, ws) = seeded();
    commit(&env, &ws, "Source/a.cpp", "two", "first local");
    commit(&env, &ws, "Source/b.cpp", "bee", "second local");
    let log = env.ok(&ws, "alice", &["log"]);
    let (second, first) = (line_of(&log, "second local"), line_of(&log, "first local"));
    assert!(second < first, "{log}");
    assert_eq!(rev(log.lines().nth(second).unwrap()), "local", "{log}");
    assert!(
        log.lines().nth(second).unwrap().ends_with("Source/b.cpp"),
        "{log}"
    );
    let map = line_of(&log, "Content/m.umap");
    assert_eq!(rev(log.lines().nth(map).unwrap()), "r1", "{log}");
    assert!(first < map, "{log}");
}

#[test]
fn log_honours_limit_filter_and_path() {
    let (env, ws) = seeded();
    commit(&env, &ws, "Source/a.cpp", "two", "first local");
    commit(&env, &ws, "Source/b.cpp", "bee", "second local");

    let one = env.ok(&ws, "alice", &["log", "-n", "1"]);
    assert!(
        one.contains("second local") && !one.contains("first local"),
        "{one}"
    );
    assert!(one.lines().skip(1).all(|l| rev(l) == "local"), "{one}");

    let filtered = env.ok(&ws, "alice", &["log", "--filter", "b.cpp"]);
    assert!(
        filtered.contains("second local") && !filtered.contains("first local"),
        "{filtered}"
    );

    let path = env.ok(&ws, "alice", &["log", "Source/a.cpp"]);
    let local = line_of(&path, "first local");
    let server = path.lines().position(|l| rev(l) == "-").unwrap();
    assert!(local < server && !path.contains("second local"), "{path}");
}

#[test]
fn a_local_deletion_is_marked_and_published_commits_are_not_local() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["rm", "Source/a.cpp"]);
    env.ok(&ws, "alice", &["commit", "-m", "drop it"]);
    let log = env.ok(&ws, "alice", &["log"]);
    assert!(log.contains("drop it (deleted)"), "{log}");
    env.ok(&ws, "alice", &["push"]);
    let after = env.ok(&ws, "alice", &["log"]);
    assert!(!after.lines().any(|l| rev(l) == "local"), "{after}");
    assert!(after.contains("drop it"), "{after}");
}

#[test]
fn log_commits_marks_local_commits() {
    let (env, ws) = seeded();
    commit(&env, &ws, "Source/a.cpp", "two", "first local");
    let log = env.ok(&ws, "alice", &["log", "--commits"]);
    assert!(log.lines().nth(1).unwrap().contains("(local)"), "{log}");
    assert_eq!(log.matches("(local)").count(), 1, "{log}");
}

#[test]
fn a_pushed_commit_is_listed_above_the_commit_it_was_built_on() {
    let (env, ws) = seeded();
    // Pushed commits are stamped in whole seconds, so this one can read as older than the server's own.
    commit(&env, &ws, "Source/b.cpp", "bee", "child");
    env.ok(&ws, "alice", &["push"]);
    let log = env.ok(&ws, "alice", &["log"]);
    assert!(
        line_of(&log, "Source/b.cpp") < line_of(&log, "Content/m.umap"),
        "{log}"
    );
}

// git 2.56.0 lists only `after` for this history: the excluded commit has the file as the merge leaves it.
#[test]
fn a_path_limit_follows_a_merge_into_the_excluded_commit() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["switch", "-c", "side"]);
    commit(&env, &ws, "Source/a.cpp", "two", "side one");
    commit(&env, &ws, "Source/a.cpp", "one", "side two");
    env.ok(&ws, "alice", &["switch", "main"]);
    commit(&env, &ws, "Source/b.cpp", "bee", "main one");
    env.ok(&ws, "alice", &["merge", "side", "-m", "merge side"]);
    commit(&env, &ws, "Source/a.cpp", "three", "after");
    for range in [&["^HEAD~2", "HEAD"][..], &["HEAD~2..HEAD"]] {
        let args = [&["log", "--format=%s"][..], range, &["--", "Source/a.cpp"]].concat();
        assert_eq!(env.ok(&ws, "alice", &args), "after\n", "{range:?}");
    }
}

// The subjects are what git 2.56 lists on an equal repository, recorded by hand.
#[test]
fn log_takes_a_remote_tracking_name_at_the_fetched_tip() {
    let (env, ws) = seeded();
    commit(&env, &ws, "Source/a.cpp", "two", "pushed");
    env.ok(&ws, "alice", &["push"]);
    commit(&env, &ws, "Source/b.cpp", "bee", "mine");
    let other = env.dir("other");
    env.ok(
        &env.dir("home"),
        "alice",
        &["clone", &env.source(REPO), other.to_str().unwrap()],
    );
    commit(&env, &other, "Source/a.cpp", "three", "theirs");
    env.ok(&other, "alice", &["push"]);

    let subjects: &[&str] = &["log", "--format=%s"];
    let log = |args: &[&str]| env.ok(&ws, "alice", &[subjects, args].concat());
    let table: [(&[&str], &str); 9] = [
        (&["origin/main"], "pushed\nseed\nseed\n"),
        (&["origin/main~1"], "seed\nseed\n"),
        (&["origin/main^"], "seed\nseed\n"),
        (&["origin/main..HEAD"], "mine\n"),
        (&["origin/main~1.."], "mine\npushed\n"),
        (&["origin/main~1..origin/main"], "pushed\n"),
        (&["HEAD..origin/main"], ""),
        (&["^origin/main", "HEAD"], "mine\n"),
        (&["origin/main", "--", "Source/a.cpp"], "pushed\nseed\n"),
    ];
    for (args, listed) in table {
        assert_eq!(log(args), listed, "{args:?}");
    }

    let ids = env.ok(&ws, "alice", &["log", "--format=%H", "HEAD"]);
    let tip = ids.lines().nth(1).unwrap();
    assert_eq!(log(&["^origin/main"]), log(&[&format!("^{tip}")]));

    let nowhere = [("PYN_SERVER", "http://127.0.0.1:1")];
    for (range, listed) in [
        ("origin/main..HEAD", "mine\n"),
        ("origin/main~1..origin/main", "pushed\n"),
    ] {
        let args = [subjects, &[range]].concat();
        let out = env.run_with_vars(&ws, "alice", &args, "UTC", &nowhere);
        assert_eq!(String::from_utf8_lossy(&out.stdout), listed, "{out:?}");
    }
}

const NOWHERE: [(&str, &str); 1] = [("PYN_SERVER", "http://127.0.0.1:1")];

/// The forms of `pyn log` that take `--ref`.
const FORMS: [&[&str]; 9] = [
    &[],
    &["Source/a.cpp"],
    &["--filter", "a.cpp"],
    &["--commits"],
    &["--commits", "--", "Source/a.cpp"],
    &["--format=%H %s"],
    &["--format=%s", "--name-status"],
    &["--json"],
    &["--json", "Source/a.cpp"],
];

/// What a listing says of its commits; a JSON one also has times and numbers that only the server knows.
fn listed(form: &[&str], out: &str) -> Vec<String> {
    if !form.contains(&"--json") {
        return out.lines().map(str::to_string).collect();
    }
    let doc: serde_json::Value = serde_json::from_str(out).unwrap();
    let entries = doc["entries"].as_array().unwrap();
    entries
        .iter()
        .map(|e| format!("{} {} {}", e["commit"], e["published"], e["summary"]))
        .collect()
}

// The subjects are what git 2.56 lists on an equal repository, recorded by hand.
#[test]
fn log_ref_takes_an_unpushed_branch_and_steps_as_it_does_offline() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one", None);
    env.seed("alice", "Source/b.cpp", "one", None);
    let ws = cloned(&env);
    commit(&env, &ws, "Source/a.cpp", "two", "pushed");
    env.ok(&ws, "alice", &["push"]);
    env.ok(&ws, "alice", &["tag", "v1.0"]);
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    commit(&env, &ws, "Source/a.cpp", "three", "first");
    commit(&env, &ws, "Source/b.cpp", "two", "second");
    env.ok(&ws, "alice", &["switch", "main"]);

    for (name, subjects) in [
        ("topic", "second\nfirst\npushed\nseed\nseed\n"),
        ("topic~1", "first\npushed\nseed\nseed\n"),
        ("topic~2", "pushed\nseed\nseed\n"),
        ("main~1", "seed\nseed\n"),
        ("origin/main~1", "seed\nseed\n"),
        ("v1.0^", "seed\nseed\n"),
    ] {
        let log = env.ok(&ws, "alice", &["log", "--ref", name, "--format=%s"]);
        assert_eq!(log, subjects, "{name}");
        for form in FORMS {
            let args = [&["log", "--ref", name], form].concat();
            let online = env.ok(&ws, "alice", &args);
            let offline = env.run_with_vars(&ws, "alice", &args, "UTC", &NOWHERE);
            let offline = String::from_utf8(offline.stdout).unwrap();
            assert_eq!(listed(form, &online), listed(form, &offline), "{args:?}");
        }
    }
}

#[test]
fn log_ref_keeps_what_the_server_has_by_the_name() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["switch", "-c", "gone"]);
    commit(&env, &ws, "Source/a.cpp", "two", "kept");
    env.ok(&ws, "alice", &["push", "-u", "origin", "gone"]);
    env.ok(&ws, "alice", &["tag", "v1.0", "gone"]);
    env.ok(&ws, "alice", &["push", "origin", "v1.0"]);
    env.ok(&ws, "alice", &["push", "--delete", "gone"]);
    env.ok(&ws, "alice", &["switch", "main"]);
    // The first workspace does not fetch this one, so its `origin/main` stays behind.
    env.seed("alice", "Source/a.cpp", "three", Some(1));

    for form in FORMS {
        let log = |name: &str| env.ok(&ws, "alice", &[&["log", "--ref", name], form].concat());
        let count = |out: &str| {
            let rows = listed(form, out);
            rows.iter().filter(|r| r.contains("seed")).count()
        };
        let (main, kept) = (log("main"), log("v1.0"));
        assert_eq!(count(&main), count(&kept) + 1, "{form:?}: {main}{kept}");
        assert_eq!(kept.matches("kept").count(), 1, "{form:?}: {kept}");
        assert!(!kept.contains("local"), "{form:?}: {kept}");
    }

    // The store has this commit, but nothing there says that the server has it: the branch is another one by now, and the
    // note that the fetch keeps of its earlier tip is lost.
    env.ok(&ws, "alice", &["switch", "-c", "moved"]);
    commit(&env, &ws, "Source/b.cpp", "two", "moved");
    env.ok(&ws, "alice", &["push", "-u", "origin", "moved"]);
    let id = env.ok(&ws, "alice", &["log", "-n", "1", "--format=%H"]);
    let id = id.trim();
    env.ok(&ws, "alice", &["switch", "main"]);
    for args in [["branch", "-D", "moved"], ["branch", "moved", "main"]] {
        env.ok(&env.dir("seed"), "alice", &args);
    }
    env.ok(&ws, "alice", &["fetch"]);
    std::fs::remove_dir_all(ws.join(".pyn/local_only/store/refs/deleted")).unwrap();
    env.take_requests();
    env.ok(&ws, "alice", &["log", id]);
    let asked = env.take_requests();
    let about = asked
        .iter()
        .filter(|r| r.contains(&format!("/commits/{id}")));
    assert_eq!(about.count(), 2, "to read it, to judge it: {asked:?}");
}

#[test]
fn log_ref_refuses_a_name_that_neither_side_knows() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["branch", "topic"]);
    for name in ["nope", "nope~1", "main~9", "nope@{1}"] {
        for form in FORMS {
            let args = [&["log", "--ref", name], form].concat();
            let out = env.run(&ws, "alice", &args);
            let json = form.contains(&"--json");
            let said = if json { &out.stdout } else { &out.stderr };
            let said = String::from_utf8_lossy(said);
            assert_eq!(out.status.code(), Some(128), "{args:?}: {said}");
            assert!(json || out.stdout.is_empty(), "{args:?}");
            assert_eq!(said.matches("ref_not_found").count(), 1, "{args:?}: {said}");
            assert_eq!(said.matches(name).count(), 1, "{args:?}: {said}");
        }
    }
    // Any other refusal of the server stays one, whatever the store has.
    let bad = [("PYN_TOKEN", "pyn_revoked")];
    for form in [&[][..], &["--commits"]] {
        let args = [&["log", "--ref", "topic"], form].concat();
        let out = env.run_with_vars(&ws, "alice", &args, "UTC", &bad);
        assert_eq!(out.status.code(), Some(128), "{args:?}: {out:?}");
        assert!(out.stdout.is_empty(), "{args:?}: {out:?}");
    }
}
