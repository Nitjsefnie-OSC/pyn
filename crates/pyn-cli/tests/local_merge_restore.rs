//! `pyn merge` and `pyn restore` in a workspace with local commits publish nothing until `pyn push` (decision #2213).

use crate::common;

use std::path::{Path, PathBuf};

use common::{Env, REPO, make_writable, start};

fn clone_with(env: &Env, name: &str, extra: &[&str]) -> PathBuf {
    let ws = env.dir(name);
    let source = env.source(REPO);
    let mut args = vec!["clone"];
    args.extend(extra);
    args.extend([source.as_str(), ws.to_str().unwrap()]);
    env.ok(&env.dir("home"), "alice", &args);
    pyn_git::canonicalize(&ws).unwrap()
}

fn seeded() -> (Env, PathBuf, PathBuf) {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one\ntwo\nthree\n", None);
    env.seed("alice", "Source/b.cpp", "bee\n", None);
    env.seed("alice", "Content/m.umap", "map one", None);
    let ws = clone_with(&env, "ws", &[]);
    // Publishes at once, to make server branches and look at what the server holds.
    let direct = clone_with(&env, "direct", &["--no-local-store"]);
    (env, ws, direct)
}

fn write(ws: &Path, path: &str, text: &str) {
    let target = ws.join(path);
    if target.exists() {
        make_writable(&target);
    }
    std::fs::write(target, text).unwrap();
}

fn read(ws: &Path, path: &str) -> String {
    std::fs::read_to_string(ws.join(path)).unwrap()
}

fn commit(env: &Env, ws: &Path, path: &str, text: &str) {
    write(ws, path, text);
    env.ok(ws, "alice", &["add", path]);
    env.ok(
        ws,
        "alice",
        &["commit", "-m", &format!("edit {path}: {text}")],
    );
}

/// A branch made on the server with one commit per file.
fn server_branch(env: &Env, direct: &Path, name: &str, files: &[(&str, &str)]) {
    env.ok(direct, "alice", &["switch", "-c", name]);
    for (path, text) in files {
        if path.starts_with("Content/") {
            env.ok(direct, "alice", &["lock", path]);
        }
        write(direct, path, text);
        env.ok(
            direct,
            "alice",
            &["commit", path, "-m", &format!("{name}: {path}")],
        );
    }
    env.ok(direct, "alice", &["switch", "main"]);
}

/// The newest commit of the server's default branch.
fn head(env: &Env, direct: &Path) -> String {
    let log = env.ok(direct, "alice", &["log", "--commits", "--limit", "1"]);
    log.lines()
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_string()
}

fn published(env: &Env, direct: &Path, path: &str) -> String {
    env.ok(direct, "alice", &["get", path])
}

fn status(env: &Env, ws: &Path) -> String {
    env.ok(ws, "alice", &["status", "--porcelain"])
}

fn parents(env: &Env, ws: &Path, rev: &str) -> bool {
    env.run(ws, "alice", &["show", &format!("{rev}^2"), "--stat"])
        .status
        .success()
}

#[test]
fn a_fast_forward_of_a_server_branch_is_published_by_push_without_new_locks() {
    let (env, ws, direct) = seeded();
    server_branch(
        &env,
        &direct,
        "feature",
        &[
            ("Source/b.cpp", "from feature\n"),
            ("Content/m.umap", "map two"),
        ],
    );
    let before = head(&env, &direct);

    let out = env.ok(&ws, "alice", &["merge", "feature"]);
    assert!(out.contains("Fast-forward"), "{out}");
    assert_eq!(read(&ws, "Source/b.cpp"), "from feature\n");
    assert_eq!(read(&ws, "Content/m.umap"), "map two");
    assert_eq!(head(&env, &direct), before, "merge publishes nothing");
    assert_eq!(status(&env, &ws), "");

    // Neither reading the server nor looking at the workspace moves the branch.
    env.ok(&ws, "alice", &["fetch"]);
    env.ok(&ws, "alice", &["log", "--commits"]);
    env.ok(&ws, "alice", &["push"]);
    assert_ne!(head(&env, &direct), before);
    assert_eq!(published(&env, &direct, "Content/m.umap"), "map two");
    assert!(!parents(&env, &ws, "HEAD"), "no merge commit");
    assert_eq!(env.ok(&ws, "alice", &["push"]), "Everything up-to-date\n");
}

#[test]
fn a_push_that_no_merge_made_still_needs_the_lock() {
    let (env, ws, direct) = seeded();
    server_branch(&env, &direct, "feature", &[("Content/m.umap", "map two")]);
    env.ok(&ws, "alice", &["fetch"]);
    env.ok(&ws, "alice", &["switch", "feature"]);
    let before = head(&env, &direct);

    let refused = env.fails(&ws, "alice", &["push", "origin", "feature:main"]);
    assert!(refused.contains("lock required"), "{refused}");
    assert_eq!(head(&env, &direct), before);
}

#[test]
fn a_merge_commit_of_a_server_branch_stays_local_until_push() {
    let (env, ws, direct) = seeded();
    server_branch(
        &env,
        &direct,
        "feature",
        &[
            ("Source/b.cpp", "from feature\n"),
            ("Content/m.umap", "map two"),
        ],
    );
    commit(&env, &ws, "Source/a.cpp", "ONE\ntwo\nthree\n");
    let before = head(&env, &direct);

    let preview = env.ok(&ws, "alice", &["merge", "--preview", "feature"]);
    assert!(preview.contains("Merge commit"), "{preview}");
    assert_eq!(read(&ws, "Source/b.cpp"), "bee\n");

    let out = env.ok(&ws, "alice", &["merge", "feature"]);
    assert!(out.contains("Merge made"), "{out}");
    assert_eq!(read(&ws, "Source/a.cpp"), "ONE\ntwo\nthree\n");
    assert_eq!(read(&ws, "Source/b.cpp"), "from feature\n");
    assert_eq!(read(&ws, "Content/m.umap"), "map two");
    assert_eq!(head(&env, &direct), before);
    assert_eq!(status(&env, &ws), "");
    assert!(parents(&env, &ws, "HEAD"));

    env.ok(&ws, "alice", &["push"]);
    assert_eq!(
        published(&env, &direct, "Source/a.cpp"),
        "ONE\ntwo\nthree\n"
    );
    assert_eq!(published(&env, &direct, "Source/b.cpp"), "from feature\n");
    assert_eq!(published(&env, &direct, "Content/m.umap"), "map two");
}

#[test]
fn a_local_branch_fast_forward_is_pushed_in_one_step_under_the_lock() {
    let (env, ws, direct) = seeded();
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    commit(&env, &ws, "Content/m.umap", "map two");
    env.ok(&ws, "alice", &["switch", "main"]);
    assert_eq!(read(&ws, "Content/m.umap"), "map one");
    let before = head(&env, &direct);

    let out = env.ok(&ws, "alice", &["merge", "topic"]);
    assert!(out.contains("Fast-forward"), "{out}");
    assert_eq!(read(&ws, "Content/m.umap"), "map two");
    assert_eq!(head(&env, &direct), before);

    env.ok(&ws, "alice", &["push"]);
    assert_eq!(published(&env, &direct, "Content/m.umap"), "map two");
}

#[test]
fn a_merge_of_an_unpushed_local_branch_is_pushed_with_its_commits() {
    let (env, ws, direct) = seeded();
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    commit(&env, &ws, "Source/b.cpp", "topic\n");
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    commit(&env, &ws, "Content/m.umap", "map two");
    env.ok(&ws, "alice", &["unlock", "Content/m.umap"]);
    env.ok(&ws, "alice", &["switch", "main"]);
    commit(&env, &ws, "Source/a.cpp", "mine\n");
    env.ok(&ws, "alice", &["merge", "topic"]);
    assert!(parents(&env, &ws, "HEAD"));

    // The side commits need the locks a push of their branch would.
    push_needs_the_lock(&env, &ws, &direct, &["push"]);
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(published(&env, &direct, "Source/a.cpp"), "mine\n");
    assert_eq!(published(&env, &direct, "Source/b.cpp"), "topic\n");
    assert_eq!(published(&env, &direct, "Content/m.umap"), "map two");
    assert_eq!(status(&env, &ws), "");
    let branches = env.ok(&direct, "alice", &["branch"]);
    assert!(!branches.contains("topic"), "{branches}");
    env.ok(&ws, "alice", &["pull"]);
    assert_eq!(status(&env, &ws), "");
}

#[test]
fn a_conflict_is_resolved_and_concluded_locally() {
    let (env, ws, direct) = seeded();
    server_branch(&env, &direct, "feature", &[("Source/b.cpp", "theirs\n")]);
    commit(&env, &ws, "Source/b.cpp", "ours\n");
    let before = head(&env, &direct);

    let out = env.run(&ws, "alice", &["merge", "feature"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("Source/b.cpp"),
        "{out:?}"
    );
    assert!(read(&ws, "Source/b.cpp").contains("<<<<<<< HEAD"));
    assert!(status(&env, &ws).contains("UU Source/b.cpp"));
    env.fails(&ws, "alice", &["commit", "-m", "too soon"]);

    env.ok(&ws, "alice", &["merge", "--abort"]);
    assert_eq!(read(&ws, "Source/b.cpp"), "ours\n");
    assert_eq!(status(&env, &ws), "");

    env.run(&ws, "alice", &["merge", "feature"]);
    write(&ws, "Source/b.cpp", "both\n");
    env.ok(&ws, "alice", &["add", "Source/b.cpp"]);
    env.ok(&ws, "alice", &["merge", "--continue"]);
    assert!(parents(&env, &ws, "HEAD"));
    assert_eq!(head(&env, &direct), before, "concluding publishes nothing");
    assert_eq!(status(&env, &ws), "");

    env.ok(&ws, "alice", &["push"]);
    assert_eq!(published(&env, &direct, "Source/b.cpp"), "both\n");
}

#[test]
fn an_exclusive_file_both_changed_needs_the_lock_even_when_held_before() {
    let (env, ws, direct) = seeded();
    server_branch(&env, &direct, "feature", &[("Content/m.umap", "theirs")]);
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    commit(&env, &ws, "Content/m.umap", "ours");
    let before = head(&env, &direct);

    let out = env.run(&ws, "alice", &["merge", "feature"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(read(&ws, "Content/m.umap"), "ours");
    env.ok(
        &ws,
        "alice",
        &["checkout", "--theirs", "--", "Content/m.umap"],
    );
    env.ok(&ws, "alice", &["add", "Content/m.umap"]);
    env.ok(&ws, "alice", &["unlock", "Content/m.umap"]);
    let refused = env.fails(&ws, "alice", &["commit", "-m", "merged"]);
    assert!(refused.contains("pyn lock Content/m.umap"), "{refused}");
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    env.ok(&ws, "alice", &["commit", "-m", "merged"]);
    assert_eq!(head(&env, &direct), before);
}

#[test]
fn new_files_the_initial_policy_shares_conflict_as_in_git() {
    let (env, ws, direct) = seeded();
    let (text, binary) = ("Source/new.cpp", "Source/new.bin");
    let add = |name: &str| {
        write(&ws, text, &format!("{name}\n"));
        write(&ws, binary, &format!("\0{name}"));
        env.ok(&ws, "alice", &["add", text, binary]);
        env.ok(&ws, "alice", &["commit", "-m", name]);
    };
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    add("theirs");
    env.ok(&ws, "alice", &["switch", "main"]);
    add("ours");

    let out = env.run(&ws, "alice", &["merge", "topic"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let said = String::from_utf8_lossy(&out.stdout);
    for line in [
        format!("CONFLICT (content): Merge conflict in {text}\n"),
        format!("CONFLICT (binary or file mode): {binary} cannot be merged"),
    ] {
        assert!(said.contains(&line), "{said}");
    }
    assert!(!said.contains("exclusive"), "{said}");
    assert!(!said.contains("pyn lock"), "{said}");
    let marked = read(&ws, text);
    assert!(marked.contains("<<<<<<< HEAD\nours\n"), "{marked}");
    assert!(
        marked.contains("=======\ntheirs\n>>>>>>> topic\n"),
        "{marked}"
    );
    assert_eq!(read(&ws, binary), "\0ours");

    write(&ws, text, "both\n");
    env.ok(&ws, "alice", &["checkout", "--theirs", "--", binary]);
    env.ok(&ws, "alice", &["add", text, binary]);
    env.ok(&ws, "alice", &["commit", "-m", "merged"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(published(&env, &direct, text), "both\n");
    assert_eq!(published(&env, &direct, binary), "\0theirs");
}

#[test]
fn a_policy_file_on_either_side_decides_for_a_file_both_sides_added() {
    let (env, ws, _direct) = seeded();
    let (listed, unlisted) = ("Source/listed.cpp", "Source/unlisted.cpp");
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    let policy = format!("[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"{listed}\"]\n");
    commit(&env, &ws, ".pyn/pyn.toml", &policy);
    commit(&env, &ws, listed, "topic\n");
    commit(&env, &ws, unlisted, "topic\n");
    env.ok(&ws, "alice", &["switch", "main"]);
    commit(&env, &ws, listed, "main\n");
    commit(&env, &ws, unlisted, "main\n");

    let exclusive = |path: &str| format!("CONFLICT (exclusive): {path} is exclusive");
    let content = format!("CONFLICT (content): Merge conflict in {unlisted}\n");
    // Only `topic` has a policy file, so on `main` every unpublished file is exclusive.
    for (here, other, second) in [
        ("topic", "main", content),
        ("main", "topic", exclusive(unlisted)),
    ] {
        env.ok(&ws, "alice", &["switch", here]);
        let out = env.run(&ws, "alice", &["merge", other]);
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(said.contains(&exclusive(listed)), "{said}");
        assert!(said.contains(&second), "{said}");
        env.ok(&ws, "alice", &["merge", "--abort"]);
    }
}

/// Commits a file the server does not have, then edits its first line on `topic` and its last on `main`.
fn new_file_edited_on_two_branches(env: &Env, ws: &Path, path: &str) {
    commit(env, ws, path, "one\ntwo\nthree\n");
    env.ok(ws, "alice", &["switch", "-c", "topic"]);
    commit(env, ws, path, "ONE\ntwo\nthree\n");
    env.ok(ws, "alice", &["switch", "main"]);
    commit(env, ws, path, "one\ntwo\nTHREE\n");
}

#[test]
fn a_new_file_the_initial_policy_makes_exclusive_is_not_merged_by_content() {
    let (env, ws, direct) = seeded();
    let path = "Content/new.obj";
    new_file_edited_on_two_branches(&env, &ws, path);

    let out = env.run(&ws, "alice", &["merge", "topic"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let said = String::from_utf8_lossy(&out.stdout);
    for line in [
        format!("CONFLICT (exclusive): {path} is exclusive"),
        "choose a side, then `pyn lock <path>`".to_string(),
    ] {
        assert!(said.contains(&line), "{said}");
    }
    assert_eq!(read(&ws, path), "one\ntwo\nTHREE\n");

    env.ok(&ws, "alice", &["checkout", "--theirs", "--", path]);
    env.ok(&ws, "alice", &["add", path]);
    env.ok(&ws, "alice", &["lock", path]);
    env.ok(&ws, "alice", &["commit", "-m", "merged"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(published(&env, &direct, path), "ONE\ntwo\nthree\n");
}

#[test]
fn a_new_file_is_exclusive_when_only_the_server_has_a_policy_file() {
    let (env, ws, _direct) = seeded();
    let path = "Source/new.cpp";
    new_file_edited_on_two_branches(&env, &ws, path);
    let rules = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\"]\n";
    env.seed("alice", ".pyn/pyn.toml", rules, None);

    let out = env.run(&ws, "alice", &["merge", "topic"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let said = String::from_utf8_lossy(&out.stdout);
    let line = format!("CONFLICT (exclusive): {path} is exclusive");
    assert!(said.contains(&line), "{said}");
}

const CONTENT_EXCLUSIVE: &str =
    "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\"]\n";
const SHARE_ALL: &str = "[meta]\ndefault = \"shared\"\n";

/// Adds `path` on a new local branch `topic` and goes back to `here`.
fn add_on_topic(env: &Env, ws: &Path, here: &str, path: &str) {
    env.ok(ws, "alice", &["switch", "-c", "topic"]);
    commit(env, ws, path, "topic\n");
    env.ok(ws, "alice", &["switch", here]);
}

/// Merges `topic`, which must stop on `path` as an exclusive file, and stages one side of it.
fn stop_and_choose(env: &Env, ws: &Path, path: &str, side: &str) {
    let out = env.run(ws, "alice", &["merge", "topic"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let said = String::from_utf8_lossy(&out.stdout);
    let line = format!("CONFLICT (exclusive): {path} is exclusive");
    assert!(said.contains(&line), "{said}");
    env.ok(ws, "alice", &["checkout", side, "--", path]);
    env.ok(ws, "alice", &["add", path]);
}

/// Puts `ws` on a local branch that follows the server's `name`, which another workspace then deletes.
fn on_a_deleted_branch(env: &Env, ws: &Path, direct: &Path, name: &str) {
    env.server_branch(ws, "alice", name);
    env.ok(direct, "alice", &["push", "origin", "--delete", name]);
}

/// A teammate commits `path` on the server's `feature`.
fn teammate_on_feature(env: &Env, path: &str) {
    let other = clone_with(env, "other", &[]);
    env.ok(&other, "alice", &["switch", "feature"]);
    commit(env, &other, path, "theirs\n");
    env.ok(&other, "alice", &["push"]);
}

/// The merge or pull `command` cannot be concluded or published: its refusal names neither a lock nor a push, and after the
/// abort a push is refused with `why`.
fn can_only_be_given_up(env: &Env, ws: &Path, command: &str, why: &str) {
    let refused = env.fails(ws, "alice", &["commit", "-m", "merged"]);
    for named in ["pyn lock", "pyn push"] {
        assert!(!refused.contains(named), "{refused}");
    }
    let abort = format!("`pyn {command} --abort`");
    assert!(refused.contains(&abort), "{refused}");
    env.ok(ws, "alice", &[command, "--abort"]);
    let push = env.fails(ws, "alice", &["push"]);
    assert!(push.contains(why), "{push}");
}

fn in_a_fresh_clone(env: &Env, branch: &str, path: &str) -> String {
    let fresh = clone_with(env, "fresh", &[]);
    env.ok(&fresh, "alice", &["switch", branch]);
    read(&fresh, path)
}

#[test]
fn a_file_that_only_the_servers_policy_file_shares_is_concluded_without_a_lock() {
    let path = "Source/new.cpp";
    for (side, conclude, chosen) in [
        (
            "--ours",
            &["commit", "-m", "merged"][..],
            "one\ntwo\nTHREE\n",
        ),
        (
            "--theirs",
            &["merge", "--continue"][..],
            "ONE\ntwo\nthree\n",
        ),
    ] {
        let (env, ws, _direct) = seeded();
        new_file_edited_on_two_branches(&env, &ws, path);
        env.seed("alice", ".pyn/pyn.toml", CONTENT_EXCLUSIVE, None);
        stop_and_choose(&env, &ws, path, side);

        env.ok(&ws, "alice", conclude);
        assert_eq!(read(&ws, path), chosen, "{side}");
        env.ok(&ws, "alice", &["pull", "--no-rebase"]);
        env.ok(&ws, "alice", &["push"]);
        assert_eq!(in_a_fresh_clone(&env, "main", path), chosen, "{side}");
    }
}

#[test]
fn a_merge_that_brings_the_first_policy_file_is_judged_by_the_policy_before_it() {
    let (env, ws, _direct) = seeded();
    let path = "Source/new.cpp";
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    commit(&env, &ws, ".pyn/pyn.toml", CONTENT_EXCLUSIVE);
    commit(&env, &ws, path, "topic\n");
    env.ok(&ws, "alice", &["switch", "main"]);
    commit(&env, &ws, path, "ours\n");
    stop_and_choose(&env, &ws, path, "--theirs");

    env.ok(&ws, "alice", &["commit", "-m", "merged"]);
    env.ok(&ws, "alice", &["push", "origin", "topic"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(in_a_fresh_clone(&env, "main", path), "topic\n");
}

/// Under the server's policy file on `main`, and under the initial policy on `feature`, which never got that file. Once the
/// server has deleted `feature`, only `main` decides.
#[test]
fn a_file_that_the_server_has_exclusive_on_either_branch_needs_its_lock_to_conclude() {
    let path = "Content/new.obj";
    for (here, policy, deleted) in [
        ("main", CONTENT_EXCLUSIVE, false),
        ("feature", SHARE_ALL, false),
        ("feature", CONTENT_EXCLUSIVE, true),
    ] {
        let (env, ws, direct) = seeded();
        if deleted {
            on_a_deleted_branch(&env, &ws, &direct, here);
        } else if here == "feature" {
            env.server_branch(&ws, "alice", here);
        }
        add_on_topic(&env, &ws, here, path);
        commit(&env, &ws, path, "ours\n");
        env.seed("alice", ".pyn/pyn.toml", policy, None);
        stop_and_choose(&env, &ws, path, "--ours");

        let refused = env.fails(&ws, "alice", &["commit", "-m", "merged"]);
        assert!(refused.contains(&format!("pyn lock {path}")), "{refused}");
        let locks = env.ok(&direct, "alice", &["locks"]);
        assert!(!locks.contains(path), "a refusal takes no lock: {locks}");
        env.ok(&ws, "alice", &["lock", path]);
        env.ok(&ws, "alice", &["commit", "-m", "merged"]);
        env.ok(&ws, "alice", &["pull", "--no-rebase"]);
        env.ok(&ws, "alice", &["push"]);
        assert_eq!(in_a_fresh_clone(&env, here, path), "ours\n", "{here}");
    }
}

#[test]
fn a_server_that_cannot_say_whether_it_shares_a_file_does_not_waive_its_lock() {
    let (env, ws, _direct) = seeded();
    let path = "Source/new.cpp";
    new_file_edited_on_two_branches(&env, &ws, path);
    env.seed("alice", ".pyn/pyn.toml", CONTENT_EXCLUSIVE, None);
    stop_and_choose(&env, &ws, path, "--ours");

    env.front.fail("/checkout", 0, usize::MAX);
    let refused = env.fails(&ws, "alice", &["commit", "-m", "merged"]);
    assert!(refused.contains(&format!("pyn lock {path}")), "{refused}");
    assert!(!parents(&env, &ws, "HEAD"), "nothing was concluded");
}

#[test]
fn an_unpublished_policy_change_decides_nothing_on_a_branch_that_is_not_the_default() {
    let (env, ws, _direct) = seeded();
    let path = "Source/new.cpp";
    env.server_branch(&ws, "alice", "feature");
    add_on_topic(&env, &ws, "feature", path);
    let rules = SHARE_ALL.to_string() + "[exclusive]\npaths = [\"Source/new.cpp\"]\n";
    commit(&env, &ws, ".pyn/pyn.toml", &rules);
    commit(&env, &ws, path, "ours\n");
    stop_and_choose(&env, &ws, path, "--ours");

    env.ok(&ws, "alice", &["commit", "-m", "merged"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(in_a_fresh_clone(&env, "feature", path), "ours\n");
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Lacks {
    NewBranch,
    DeletedBranch,
    PolicyChange,
}

/// The server judges the push of a branch it lacks, new or deleted there, by the policy at the commit it starts from, and
/// one that changes the policy by that change; it can grant the lock those ask for only once it has them.
#[test]
fn what_the_server_does_not_have_is_published_before_the_merge_is_concluded() {
    for lacks in [Lacks::NewBranch, Lacks::DeletedBranch, Lacks::PolicyChange] {
        let (env, ws, direct) = seeded();
        let (here, path) = match lacks {
            Lacks::PolicyChange => ("main", "Source/new.cpp"),
            _ => ("feature", "Content/new.obj"),
        };
        match lacks {
            Lacks::NewBranch => drop(env.ok(&ws, "alice", &["switch", "-c", here])),
            Lacks::DeletedBranch => on_a_deleted_branch(&env, &ws, &direct, here),
            Lacks::PolicyChange => {}
        }
        if lacks != Lacks::PolicyChange {
            env.seed("alice", ".pyn/pyn.toml", SHARE_ALL, None);
        }
        add_on_topic(&env, &ws, here, path);
        if lacks == Lacks::PolicyChange {
            let rules = SHARE_ALL.to_string() + "[exclusive]\npaths = [\"Source/new.cpp\"]\n";
            commit(&env, &ws, ".pyn/pyn.toml", &rules);
        }
        commit(&env, &ws, path, "ours\n");
        stop_and_choose(&env, &ws, path, "--theirs");
        let refused = env.fails(&ws, "alice", &["commit", "-m", "merged"]);
        assert!(refused.contains("publish the branch"), "{refused}");
        assert!(!refused.contains("pyn lock"), "{refused}");

        env.ok(&ws, "alice", &["merge", "--abort"]);
        // A deleted branch is still the upstream, so the command that the message names is enough.
        match lacks {
            Lacks::DeletedBranch => env.ok(&ws, "alice", &["push"]),
            _ => env.ok(&ws, "alice", &["push", "--set-upstream", "origin", here]),
        };
        stop_and_choose(&env, &ws, path, "--theirs");
        env.ok(&ws, "alice", &["lock", path]);
        env.ok(&ws, "alice", &["commit", "-m", "merged"]);
        env.ok(&ws, "alice", &["push"]);
        assert_eq!(in_a_fresh_clone(&env, here, path), "topic\n", "{lacks:?}");
    }
}

#[test]
fn a_merge_on_a_deleted_branch_that_a_push_cannot_bring_back_names_no_push() {
    let path = "Content/new.obj";
    let (env, ws, direct) = seeded();
    env.server_branch(&ws, "alice", "feature");
    teammate_on_feature(&env, "Source/b.cpp");
    env.ok(&ws, "alice", &["fetch"]);
    env.ok(&direct, "alice", &["push", "origin", "--delete", "feature"]);
    env.seed("alice", ".pyn/pyn.toml", SHARE_ALL, None);
    add_on_topic(&env, &ws, "feature", path);
    commit(&env, &ws, path, "ours\n");
    stop_and_choose(&env, &ws, path, "--ours");

    can_only_be_given_up(&env, &ws, "merge", "non-fast-forward");
    assert_eq!(read(&ws, path), "ours\n");
}

#[test]
fn a_merge_on_a_branch_the_server_lacks_is_concluded_after_the_commands_the_refusal_names() {
    let path = "Content/new.obj";
    // Whether this workspace deletes `feature`, where it had one, and whether its commit was pushed before.
    for (deleted_here, pushed) in [
        (None, false),
        (Some(true), false),
        (Some(true), true),
        (Some(false), false),
        (Some(false), true),
    ] {
        let state = format!("{deleted_here:?}, {pushed}");
        let (env, ws, direct) = seeded();
        match deleted_here {
            None => drop(env.ok(&ws, "alice", &["switch", "-c", "feature"])),
            Some(_) => env.server_branch(&ws, "alice", "feature"),
        }
        add_on_topic(&env, &ws, "feature", path);
        commit(&env, &ws, path, "ours\n");
        if pushed {
            env.ok(&ws, "alice", &["push"]);
        }
        if let Some(here) = deleted_here {
            let deletes = if here { &ws } else { &direct };
            env.ok(deletes, "alice", &["push", "origin", "--delete", "feature"]);
        }
        env.seed("alice", ".pyn/pyn.toml", SHARE_ALL, None);
        stop_and_choose(&env, &ws, path, "--theirs");

        let refused = env.fails(&ws, "alice", &["commit", "-m", "merged"]);
        let named = refused.split('`').skip(1).step_by(2);
        for command in named.filter(|c| c.starts_with("pyn ")) {
            let args: Vec<&str> = command.split(' ').skip(1).collect();
            let out = env.run(&ws, "alice", &args);
            let why = String::from_utf8_lossy(&out.stderr);
            assert!(
                out.status.success(),
                "{state}: {refused}\n`{command}`: {why}"
            );
        }
        stop_and_choose(&env, &ws, path, "--theirs");
        env.ok(&ws, "alice", &["lock", path]);
        env.ok(&ws, "alice", &["commit", "-m", "merged"]);
        env.ok(&ws, "alice", &["push"]);
        assert_eq!(
            in_a_fresh_clone(&env, "feature", path),
            "topic\n",
            "{state}"
        );
    }
}

#[test]
fn a_pull_whose_branch_was_deleted_meanwhile_names_neither_a_lock_nor_a_push() {
    let (env, ws, direct) = seeded();
    let path = "Content/new.obj";
    env.server_branch(&ws, "alice", "feature");
    commit(&env, &ws, path, "ours\n");
    teammate_on_feature(&env, path);
    env.seed("alice", ".pyn/pyn.toml", SHARE_ALL, None);
    env.ok(&direct, "alice", &["update"]);
    env.ok(&direct, "alice", &["merge", "feature"]);

    let stopped = env.fails(&ws, "alice", &["pull", "--no-rebase"]);
    let line = format!("CONFLICT (exclusive): {path} is exclusive");
    assert!(stopped.contains(&line), "{stopped}");
    env.ok(&direct, "alice", &["push", "origin", "--delete", "feature"]);
    env.ok(&ws, "alice", &["checkout", "--ours", "--", path]);
    env.ok(&ws, "alice", &["add", path]);

    can_only_be_given_up(&env, &ws, "pull", "non-fast-forward");
    assert_eq!(read(&ws, path), "ours\n");
}

#[test]
fn no_commit_stops_before_the_merge_commit() {
    let (env, ws, direct) = seeded();
    server_branch(&env, &direct, "feature", &[("Source/b.cpp", "theirs\n")]);
    commit(&env, &ws, "Source/a.cpp", "mine\n");
    let before = head(&env, &direct);

    env.ok(&ws, "alice", &["merge", "--no-commit", "feature"]);
    assert_eq!(read(&ws, "Source/b.cpp"), "theirs\n");
    assert!(!parents(&env, &ws, "HEAD"));
    env.ok(&ws, "alice", &["commit", "-m", "joined"]);
    assert!(parents(&env, &ws, "HEAD"));
    assert_eq!(head(&env, &direct), before);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(published(&env, &direct, "Source/b.cpp"), "theirs\n");
}

#[test]
fn putting_files_back_keeps_a_resolution_that_is_not_staged_yet() {
    const A: &str = "Source/a.cpp";
    const B: &str = "Source/b.cpp";
    let (env, ws, direct) = seeded();
    server_branch(&env, &direct, "feature", &[(A, "one\ntheirs\nthree\n")]);
    commit(&env, &ws, A, "one\nours\nthree\n");
    let stopped = env.run(&ws, "alice", &["merge", "feature"]);
    assert_eq!(stopped.status.code(), Some(1), "{stopped:?}");
    write(&ws, A, "by hand\n");
    write(&ws, B, "edited\n");

    for command in [
        &["restore", A][..],
        &["restore", "--yes", A],
        &["restore", B, A],
        &["restore", A, "."],
        &["restore", "Source"],
        &["restore", "."],
        &["checkout", "--", A],
        &["checkout", "--", "."],
    ] {
        let out = env.run(&ws, "alice", command);
        let said = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{command:?}: {said}");
        assert_eq!(
            said.trim_end(),
            format!("error: path '{A}' is unmerged"),
            "{command:?}"
        );
        assert_eq!(read(&ws, A), "by hand\n", "{command:?}");
        assert_eq!(read(&ws, B), "edited\n", "{command:?}");
    }

    env.ok(&ws, "alice", &["restore", B]);
    assert_eq!(read(&ws, B), "bee\n");
    env.ok(&ws, "alice", &["add", A]);
    write(&ws, A, "later\n");
    env.ok(&ws, "alice", &["restore", "."]);
    assert_eq!(read(&ws, A), "by hand\n");
}

#[test]
fn a_merge_keeps_unrelated_edits_and_refuses_to_overwrite_the_others() {
    let (env, ws, direct) = seeded();
    server_branch(&env, &direct, "feature", &[("Source/b.cpp", "theirs\n")]);
    write(&ws, "Source/b.cpp", "edited");
    let refused = env.fails(&ws, "alice", &["merge", "feature"]);
    assert!(refused.contains("Source/b.cpp"), "{refused}");
    assert_eq!(read(&ws, "Source/b.cpp"), "edited");

    env.ok(&ws, "alice", &["checkout", "--", "Source/b.cpp"]);
    write(&ws, "Source/a.cpp", "work in progress");
    env.ok(&ws, "alice", &["merge", "feature"]);
    assert_eq!(read(&ws, "Source/a.cpp"), "work in progress");
    assert_eq!(status(&env, &ws), " M Source/a.cpp\n");
}

#[test]
fn a_criss_cross_merges_over_a_virtual_base() {
    let (env, ws, direct) = seeded();
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    commit(&env, &ws, "Source/a.cpp", "one\ntwo\nTHREE\n");
    env.ok(&ws, "alice", &["switch", "main"]);
    commit(&env, &ws, "Source/a.cpp", "ONE\ntwo\nthree\n");
    env.ok(&ws, "alice", &["branch", "old-main"]);
    env.ok(&ws, "alice", &["merge", "topic"]);
    env.ok(&ws, "alice", &["switch", "topic"]);
    env.ok(&ws, "alice", &["merge", "old-main"]);
    commit(&env, &ws, "Source/b.cpp", "topic\n");
    env.ok(&ws, "alice", &["switch", "main"]);
    commit(&env, &ws, "Source/a.cpp", "ONE\nTWO\nTHREE\n");
    let before = head(&env, &direct);

    env.ok(&ws, "alice", &["merge", "topic"]);
    assert_eq!(read(&ws, "Source/a.cpp"), "ONE\nTWO\nTHREE\n");
    assert_eq!(read(&ws, "Source/b.cpp"), "topic\n");
    assert_eq!(head(&env, &direct), before);
}

#[test]
fn restore_changes_the_working_copy_and_publishes_nothing() {
    let (env, ws, direct) = seeded();
    env.ok(&direct, "alice", &["lock", "Content/m.umap"]);
    write(&direct, "Content/m.umap", "map two");
    env.ok(&direct, "alice", &["commit", "Content/m.umap", "-m", "two"]);
    env.ok(&ws, "alice", &["pull"]);
    let before = head(&env, &direct);

    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    env.ok(&ws, "alice", &["restore", "Content/m.umap", "1"]);
    assert_eq!(read(&ws, "Content/m.umap"), "map one");
    assert_eq!(status(&env, &ws), " M Content/m.umap\n");
    assert_eq!(head(&env, &direct), before);

    env.ok(
        &ws,
        "alice",
        &["restore", "--staged", "--source", "1", "Content/m.umap"],
    );
    assert_eq!(status(&env, &ws), "M  Content/m.umap\n");
    env.fails(&ws, "alice", &["restore", "Content/m.umap", "1", "-m", "x"]);

    env.ok(&ws, "alice", &["commit", "-m", "back to the first map"]);
    assert_eq!(head(&env, &direct), before);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(published(&env, &direct, "Content/m.umap"), "map one");
}

#[test]
fn restore_with_staged_and_source_leaves_the_working_copy() {
    let (env, ws, direct) = seeded();
    env.ok(&direct, "alice", &["lock", "Content/m.umap"]);
    write(&direct, "Content/m.umap", "map two");
    env.ok(&direct, "alice", &["commit", "Content/m.umap", "-m", "two"]);
    env.ok(&ws, "alice", &["pull"]);

    env.ok(
        &ws,
        "alice",
        &["restore", "--staged", "--source", "1", "Content/m.umap"],
    );
    assert_eq!(read(&ws, "Content/m.umap"), "map two");
    assert_eq!(status(&env, &ws), "MM Content/m.umap\n");
    let before = head(&env, &direct);
    env.ok(&ws, "alice", &["commit", "-m", "unlocked"]);
    let refused = env.fails(&ws, "alice", &["push"]);
    assert!(refused.contains("lock required"), "{refused}");
    assert_eq!(head(&env, &direct), before);
}

/// A workspace whose `main` was fast-forwarded by `pyn merge` to a server branch that changed an exclusive file.
fn forwarded() -> (Env, PathBuf, PathBuf) {
    let (env, ws, direct) = seeded();
    env.ok(&direct, "alice", &["branch", "release"]);
    server_branch(&env, &direct, "feature", &[("Content/m.umap", "map two")]);
    env.ok(&ws, "alice", &["fetch"]);
    env.ok(&ws, "alice", &["merge", "feature"]);
    (env, ws, direct)
}

fn push_needs_the_lock(env: &Env, ws: &Path, direct: &Path, args: &[&str]) {
    let before = head(env, direct);
    let refused = env.fails(ws, "alice", args);
    assert!(refused.contains("lock required"), "{refused}");
    assert_eq!(head(env, direct), before, "nothing was published");
}

#[test]
fn a_branch_moved_since_the_fast_forward_needs_the_lock_even_when_moved_back() {
    let (env, ws, direct) = forwarded();
    commit(&env, &ws, "Source/a.cpp", "mine\n");
    env.ok(&ws, "alice", &["reset", "--hard", "--yes", "HEAD~1"]);
    assert_eq!(read(&ws, "Content/m.umap"), "map two");
    push_needs_the_lock(&env, &ws, &direct, &["push"]);

    env.ok(&ws, "alice", &["reset", "--hard", "--yes", "origin/main"]);
    env.ok(&ws, "alice", &["merge", "feature"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(published(&env, &direct, "Content/m.umap"), "map two");
}

#[test]
fn a_recreated_branch_does_not_inherit_the_fast_forward() {
    let (env, ws, direct) = forwarded();
    env.ok(&ws, "alice", &["switch", "feature"]);
    env.ok(&ws, "alice", &["branch", "-D", "main"]);
    env.ok(&ws, "alice", &["branch", "main", "origin/feature"]);
    env.ok(&ws, "alice", &["branch", "-u", "origin/main", "main"]);
    env.ok(&ws, "alice", &["switch", "main"]);
    push_needs_the_lock(&env, &ws, &direct, &["push"]);
}

#[test]
fn a_fast_forward_is_published_only_to_the_branch_it_was_made_on() {
    let (env, ws, direct) = forwarded();
    push_needs_the_lock(&env, &ws, &direct, &["push", "origin", "main:release"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(published(&env, &direct, "Content/m.umap"), "map two");
}

#[test]
fn commits_on_top_of_a_fast_forward_publish_all_or_nothing() {
    let (env, ws, direct) = forwarded();
    commit(&env, &ws, "Source/a.cpp", "mine\n");
    push_needs_the_lock(&env, &ws, &direct, &["push"]);
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(published(&env, &direct, "Content/m.umap"), "map two");
    assert_eq!(published(&env, &direct, "Source/a.cpp"), "mine\n");
}

#[test]
fn a_fast_forward_the_server_moved_past_is_refused_and_can_be_made_again() {
    let (env, ws, direct) = forwarded();
    write(&direct, "Source/a.cpp", "theirs\n");
    env.ok(
        &direct,
        "alice",
        &["commit", "Source/a.cpp", "-m", "main moves"],
    );
    let before = head(&env, &direct);

    let refused = env.fails(&ws, "alice", &["push"]);
    assert!(refused.contains("non-fast-forward"), "{refused}");
    assert_eq!(head(&env, &direct), before);
    env.ok(&ws, "alice", &["fetch"]);
    let refused = env.fails(&ws, "alice", &["push"]);
    assert!(
        refused.contains("pyn reset --hard origin/main"),
        "{refused}"
    );

    env.ok(&ws, "alice", &["reset", "--hard", "--yes", "origin/main"]);
    env.ok(&ws, "alice", &["merge", "feature"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(published(&env, &direct, "Content/m.umap"), "map two");
    assert_eq!(published(&env, &direct, "Source/a.cpp"), "theirs\n");
}

#[test]
fn a_fast_forward_the_server_already_took_reports_no_success() {
    let (env, ws, direct) = forwarded();
    env.ok(&direct, "alice", &["merge", "feature"]);
    write(&direct, "Source/a.cpp", "later\n");
    env.ok(
        &direct,
        "alice",
        &["commit", "Source/a.cpp", "-m", "main moves"],
    );
    let before = head(&env, &direct);

    let refused = env.fails(&ws, "alice", &["push"]);
    assert!(refused.contains("non-fast-forward"), "{refused}");
    assert_eq!(head(&env, &direct), before);
    env.ok(&ws, "alice", &["pull"]);
    assert_eq!(read(&ws, "Source/a.cpp"), "later\n");
}

#[test]
fn restore_asks_before_overwriting_an_untracked_file() {
    let (env, ws, direct) = seeded();
    env.ok(&direct, "alice", &["lock", "Content/n.umap"]);
    write(&direct, "Content/n.umap", "new map");
    env.ok(&direct, "alice", &["add", "Content/n.umap"]);
    env.ok(&direct, "alice", &["commit", "-m", "n"]);
    write(&ws, "Content/n.umap", "my own work");

    let refused = env.fails(&ws, "alice", &["restore", "Content/n.umap", "1"]);
    assert!(!refused.contains("exclusive"), "{refused}");
    assert_eq!(read(&ws, "Content/n.umap"), "my own work");
    env.ok(&ws, "alice", &["restore", "Content/n.umap", "1", "--yes"]);
    assert_eq!(read(&ws, "Content/n.umap"), "new map");
}

#[test]
fn restore_staged_with_a_revision_names_the_source_form() {
    let (env, ws, _direct) = seeded();
    let out = env.run(
        &ws,
        "alice",
        &["restore", "--staged", "Content/m.umap", "1"],
    );
    assert_eq!(out.status.code(), Some(129), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("--source"),
        "{out:?}"
    );
}

#[test]
fn keeping_a_file_the_server_deleted_is_refused_for_the_lock_before_sending() {
    let (env, ws, direct) = seeded();
    commit(&env, &ws, "Content/m.umap", "map mine");
    env.ok(&direct, "alice", &["lock", "Content/m.umap"]);
    env.ok(&direct, "alice", &["rm", "Content/m.umap"]);
    env.ok(&direct, "alice", &["commit", "-m", "drop the map"]);
    env.fails(&ws, "alice", &["pull"]);
    write(&ws, "Content/m.umap", "map mine");
    env.ok(&ws, "alice", &["add", "Content/m.umap"]);
    env.ok(&ws, "alice", &["commit", "-m", "keep the map"]);
    let before = head(&env, &direct);

    let refused = env.fails(&ws, "alice", &["push"]);
    assert!(refused.contains("hold no live lock"), "{refused}");
    assert_eq!(head(&env, &direct), before);

    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(published(&env, &direct, "Content/m.umap"), "map mine");
}

#[test]
fn a_pushed_restore_is_recorded_as_a_restore() {
    let (env, ws, direct) = seeded();
    env.ok(&direct, "alice", &["lock", "Content/m.umap"]);
    write(&direct, "Content/m.umap", "map two");
    env.ok(&direct, "alice", &["commit", "Content/m.umap", "-m", "two"]);
    env.ok(&ws, "alice", &["pull"]);

    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    env.ok(&ws, "alice", &["restore", "Content/m.umap", "1"]);
    env.ok(&ws, "alice", &["add", "Content/m.umap"]);
    env.ok(&ws, "alice", &["commit", "-m", "first map again"]);
    env.ok(
        &ws,
        "alice",
        &["commit", "--amend", "-m", "the first map again"],
    );
    commit(&env, &ws, "Source/a.cpp", "mine\n");
    // A replay keeps the record.
    write(&direct, "Source/b.cpp", "theirs\n");
    env.ok(
        &direct,
        "alice",
        &["commit", "Source/b.cpp", "-m", "main moves"],
    );
    env.ok(&ws, "alice", &["pull", "--rebase"]);
    env.ok(&ws, "alice", &["push"]);

    let history = env.ok(&direct, "alice", &["history", "Content/m.umap"]);
    assert!(history.contains("restored from r1"), "{history}");
}

#[test]
fn status_reports_the_local_state_when_the_upstream_branch_is_gone() {
    let (env, ws, direct) = seeded();
    server_branch(
        &env,
        &direct,
        "feature",
        &[("Source/b.cpp", "feature bee\n")],
    );
    env.ok(&ws, "alice", &["fetch"]);
    env.ok(&ws, "alice", &["switch", "feature"]);
    commit(&env, &ws, "Source/a.cpp", "mine\n");
    env.ok(&direct, "alice", &["push", "origin", "--delete", "feature"]);
    write(&ws, "Source/b.cpp", "edited\n");
    let long = env.ok(&ws, "alice", &["status"]);
    assert!(long.contains("upstream is gone"), "{long}");
    assert!(long.contains("1 local commit"), "{long}");
    let short = env.ok(&ws, "alice", &["status", "-sb"]);
    assert!(
        short.starts_with("## feature...origin/feature [gone]\n"),
        "{short}"
    );
    assert!(short.contains(" M Source/b.cpp"), "{short}");
    let json = env.ok(&ws, "alice", &["status", "--json"]);
    assert!(json.contains("\"upstream_gone\":true"), "{json}");

    // Deleting from this workspace also drops the remote-tracking ref.
    env.ok(&ws, "alice", &["fetch"]);
    env.ok(&direct, "alice", &["branch", "feature"]);
    env.ok(&ws, "alice", &["fetch"]);
    env.ok(&ws, "alice", &["push", "origin", "--delete", "feature"]);
    let long = env.ok(&ws, "alice", &["status"]);
    assert!(long.contains("upstream is gone"), "{long}");
    // The commit that was only on the deleted branch is now unpublished too.
    assert!(long.contains("2 local commit"), "{long}");
}

#[test]
fn commands_keep_working_when_the_upstream_branch_is_gone() {
    let (env, ws, direct) = seeded();
    server_branch(
        &env,
        &direct,
        "feature",
        &[("Source/b.cpp", "feature bee\n")],
    );
    env.ok(&ws, "alice", &["fetch"]);
    env.ok(&ws, "alice", &["switch", "feature"]);
    commit(&env, &ws, "Source/a.cpp", "mine\n");
    env.ok(&direct, "alice", &["push", "origin", "--delete", "feature"]);

    for args in [
        &["log"][..],
        &["files"],
        &["ls"],
        &["history", "Source/b.cpp"],
        &["get", "Source/b.cpp"],
        &["lock", "Content/m.umap"],
        &["unlock", "Content/m.umap"],
    ] {
        env.ok(&ws, "alice", args);
    }
    // `update` would put another branch's files here.
    let refused = env.fails(&ws, "alice", &["update"]);
    assert!(refused.contains("branch_not_found"), "{refused}");
    assert_eq!(read(&ws, "Source/b.cpp"), "feature bee\n");
}

#[test]
fn two_fast_forwards_publish_in_one_push() {
    let (env, ws, direct) = forwarded();
    env.ok(&direct, "alice", &["switch", "feature"]);
    server_branch(&env, &direct, "next", &[("Source/b.cpp", "next\n")]);
    env.ok(&ws, "alice", &["fetch"]);
    env.ok(&ws, "alice", &["merge", "next"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(published(&env, &direct, "Content/m.umap"), "map two");
    assert_eq!(published(&env, &direct, "Source/b.cpp"), "next\n");
}

#[test]
fn a_fast_forward_made_behind_the_server_is_published() {
    let (env, ws, direct) = seeded();
    write(&direct, "Source/a.cpp", "moved\n");
    env.ok(
        &direct,
        "alice",
        &["commit", "Source/a.cpp", "-m", "main moves"],
    );
    server_branch(&env, &direct, "feature", &[("Content/m.umap", "map two")]);
    env.ok(&ws, "alice", &["fetch"]);
    env.ok(&ws, "alice", &["merge", "feature"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(published(&env, &direct, "Content/m.umap"), "map two");
}

#[test]
fn a_reset_to_the_current_commit_keeps_the_fast_forward() {
    let (env, ws, direct) = forwarded();
    env.ok(&ws, "alice", &["reset"]);
    env.ok(&ws, "alice", &["reset", "--hard", "--yes", "HEAD"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(published(&env, &direct, "Content/m.umap"), "map two");
}

/// `forwarded`, on a `main` that follows no server branch.
fn forwarded_without_upstream() -> (Env, PathBuf, PathBuf) {
    let (env, ws, direct) = seeded();
    env.ok(&direct, "alice", &["branch", "release"]);
    server_branch(&env, &direct, "feature", &[("Content/m.umap", "map two")]);
    env.ok(&ws, "alice", &["fetch"]);
    env.ok(&ws, "alice", &["branch", "--unset-upstream"]);
    env.ok(&ws, "alice", &["merge", "feature"]);
    (env, ws, direct)
}

#[test]
fn a_fast_forward_of_a_branch_without_an_upstream_is_published_to_its_name() {
    let (env, ws, direct) = forwarded_without_upstream();
    push_needs_the_lock(&env, &ws, &direct, &["push", "origin", "main:release"]);
    env.ok(&ws, "alice", &["push", "origin", "main"]);
    assert_eq!(published(&env, &direct, "Content/m.umap"), "map two");
}

/// The commands a refusal names to recover without a lock, in order.
fn recovery(refused: &str) -> Vec<Vec<&str>> {
    refused
        .split('`')
        .skip(1)
        .step_by(2)
        .filter_map(|c| c.strip_prefix("pyn "))
        .map(|c| c.split_whitespace().collect::<Vec<_>>())
        .filter(|c| matches!(c.first(), Some(&("switch" | "branch" | "reset" | "merge"))))
        .collect()
}

fn recover(env: &Env, ws: &Path, refused: &str) {
    let commands = recovery(refused);
    assert!(!commands.is_empty(), "{refused}");
    for mut args in commands {
        if args.first() == Some(&"reset") {
            args.push("--yes");
        }
        env.ok(ws, "alice", &args);
    }
}

#[test]
fn the_commands_a_lock_refusal_names_publish_without_the_lock() {
    for (env, ws, direct) in [forwarded(), forwarded_without_upstream()] {
        commit(&env, &ws, "Source/a.cpp", "mine\n");
        env.ok(&ws, "alice", &["reset", "--hard", "--yes", "HEAD~1"]);
        let refused = env.fails(&ws, "alice", &["push", "origin", "main"]);
        recover(&env, &ws, &refused);
        env.ok(&ws, "alice", &["push", "origin", "main"]);
        assert_eq!(published(&env, &direct, "Content/m.umap"), "map two");
    }
}

#[test]
fn a_lock_refusal_of_new_commits_names_no_way_around_the_lock() {
    let (env, ws, direct) = forwarded();
    commit(&env, &ws, "Source/a.cpp", "mine\n");
    let before = head(&env, &direct);
    let refused = env.fails(&ws, "alice", &["push"]);
    assert!(recovery(&refused).is_empty(), "{refused}");
    assert_eq!(head(&env, &direct), before);
}

#[test]
fn a_moved_server_branch_can_be_merged_again_without_an_upstream() {
    let (env, ws, direct) = forwarded_without_upstream();
    write(&direct, "Source/a.cpp", "theirs\n");
    env.ok(
        &direct,
        "alice",
        &["commit", "Source/a.cpp", "-m", "main moves"],
    );
    env.ok(&ws, "alice", &["fetch"]);
    let refused = env.fails(&ws, "alice", &["push", "origin", "main"]);
    recover(&env, &ws, &refused);
    env.ok(&ws, "alice", &["push", "origin", "main"]);
    assert_eq!(published(&env, &direct, "Content/m.umap"), "map two");
    assert_eq!(published(&env, &direct, "Source/a.cpp"), "theirs\n");
}

/// A server whose map is at r2, with a local-store workspace that has pulled both revisions.
fn two_revisions() -> (Env, PathBuf, PathBuf) {
    let (env, ws, direct) = seeded();
    env.ok(&direct, "alice", &["lock", "Content/m.umap"]);
    write(&direct, "Content/m.umap", "map two");
    env.ok(&direct, "alice", &["commit", "Content/m.umap", "-m", "two"]);
    env.ok(&ws, "alice", &["pull"]);
    (env, ws, direct)
}

#[test]
fn restore_source_asks_before_overwriting_an_edited_exclusive_file() {
    let (env, ws, _direct) = two_revisions();
    write(&ws, "Content/m.umap", "my edit");
    env.fails(
        &ws,
        "alice",
        &["restore", "--source", "1", "Content/m.umap"],
    );
    assert_eq!(read(&ws, "Content/m.umap"), "my edit");
    env.ok(
        &ws,
        "alice",
        &["restore", "--source", "1", "--yes", "Content/m.umap"],
    );
    assert_eq!(read(&ws, "Content/m.umap"), "map one");
}

#[test]
fn restore_source_asks_before_overwriting_an_untracked_file() {
    let (env, ws, direct) = two_revisions();
    env.ok(&direct, "alice", &["lock", "Content/n.umap"]);
    write(&direct, "Content/n.umap", "new map");
    env.ok(&direct, "alice", &["add", "Content/n.umap"]);
    env.ok(&direct, "alice", &["commit", "-m", "n"]);
    write(&ws, "Content/n.umap", "my own work");
    env.fails(
        &ws,
        "alice",
        &["restore", "--source", "1", "Content/n.umap"],
    );
    assert_eq!(read(&ws, "Content/n.umap"), "my own work");
}

#[test]
fn restore_source_over_content_equal_to_the_source_asks_nothing() {
    let (env, ws, _direct) = two_revisions();
    write(&ws, "Content/m.umap", "map one");
    env.ok(
        &ws,
        "alice",
        &["restore", "--source", "1", "Content/m.umap"],
    );
    assert_eq!(read(&ws, "Content/m.umap"), "map one");
}

#[test]
fn restore_source_of_a_shared_file_with_edits_is_refused_and_keeps_them() {
    let (env, ws, _direct) = two_revisions();
    write(&ws, "Source/a.cpp", "my edit\n");
    env.fails(&ws, "alice", &["restore", "--source", "1", "Source/a.cpp"]);
    assert_eq!(read(&ws, "Source/a.cpp"), "my edit\n");
}

#[cfg(unix)]
#[test]
fn restore_source_of_a_file_only_its_mode_changed_asks_first() {
    let (env, ws, _direct) = two_revisions();
    write(&ws, "Content/m.umap", "map one");
    std::fs::set_permissions(
        ws.join("Content/m.umap"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    env.fails(
        &ws,
        "alice",
        &["restore", "--source", "1", "Content/m.umap"],
    );
    env.ok(
        &ws,
        "alice",
        &["restore", "--source", "1", "--yes", "Content/m.umap"],
    );
}

/// The arguments of the `pyn merge` a refusal names.
fn merge_argument(refused: &str) -> String {
    let merge = recovery(refused)
        .into_iter()
        .find(|c| c.first() == Some(&"merge"))
        .unwrap_or_else(|| panic!("no merge named: {refused}"));
    merge[1].to_string()
}

#[test]
fn the_merge_a_refused_fast_forward_names_is_the_noted_commit() {
    let (env, ws, direct) = forwarded();
    let noted = head(&env, &ws);
    write(&direct, "Source/a.cpp", "theirs\n");
    env.ok(
        &direct,
        "alice",
        &["commit", "Source/a.cpp", "-m", "main moves"],
    );
    env.ok(&direct, "alice", &["switch", "feature"]);
    write(&direct, "Source/b.cpp", "feature moved\n");
    env.ok(
        &direct,
        "alice",
        &["commit", "Source/b.cpp", "-m", "feature moves"],
    );
    env.ok(&ws, "alice", &["fetch"]);
    let refused = env.fails(&ws, "alice", &["push"]);
    let named = merge_argument(&refused);
    assert_ne!(named, "feature", "{refused}");
    assert!(noted.starts_with(&named), "{named} is not {noted}");
    recover(&env, &ws, &refused);
    assert_eq!(read(&ws, "Content/m.umap"), "map two");
    assert_eq!(read(&ws, "Source/b.cpp"), "bee\n");
}

#[test]
fn the_hint_to_set_an_upstream_says_what_the_branch_then_follows() {
    let (env, ws, direct) = forwarded_without_upstream();
    write(&direct, "Source/a.cpp", "theirs\n");
    env.ok(
        &direct,
        "alice",
        &["commit", "Source/a.cpp", "-m", "main moves"],
    );
    env.ok(&ws, "alice", &["fetch"]);
    let refused = env.fails(&ws, "alice", &["push", "origin", "main"]);
    assert!(
        refused.contains("--set-upstream-to=origin/main"),
        "{refused}"
    );
    assert!(refused.contains("then follows origin/main"), "{refused}");
}
