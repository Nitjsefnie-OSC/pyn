//! `pyn cherry-pick` in a workspace with `local_store` on, against a real server. Real git reads the store as an
//! oracle for semantics only.

use crate::common;

use std::path::{Path, PathBuf};
use std::process::Command;

use common::{Env, REPO, start};

pub fn clone_with(env: &Env, name: &str, extra: &[&str]) -> PathBuf {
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
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn read(ws: &Path, path: &str) -> String {
    std::fs::read_to_string(ws.join(path)).unwrap()
}

fn write(ws: &Path, path: &str, text: &str) {
    let target = ws.join(path);
    if target.exists() {
        let mut perms = std::fs::metadata(&target).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        std::fs::set_permissions(&target, perms).unwrap();
    }
    if let Some(dir) = target.parent() {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(target, text).unwrap();
}

fn commit_local(env: &Env, ws: &Path, path: &str, text: &str, message: &str) {
    write(ws, path, text);
    env.ok(ws, "alice", &["add", path]);
    env.ok(ws, "alice", &["commit", "-m", message]);
}

pub fn seeded() -> (Env, PathBuf) {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one\ntwo\nthree\n", None);
    env.seed("alice", "Source/b.cpp", "bee", None);
    env.seed("alice", "Content/m.umap", "map", None);
    let ws = clone_with(&env, "ws", &["--local-store"]);
    (env, ws)
}

/// `feature` holds three commits on top of the shared start: a change to `a.cpp`, a new `Source/c.cpp` and a change to
/// `b.cpp`. The workspace ends on `main`, which is untouched.
fn with_feature() -> (Env, PathBuf) {
    let (env, ws) = seeded();
    env.server_branch(&ws, "alice", "feature");
    commit_local(&env, &ws, "Source/a.cpp", "ONE\ntwo\nthree\n", "feature a");
    commit_local(&env, &ws, "Source/c.cpp", "cee", "feature c");
    commit_local(&env, &ws, "Source/b.cpp", "bee2", "feature b");
    env.ok(&ws, "alice", &["push"]);
    env.ok(&ws, "alice", &["switch", "main"]);
    env.ok(&ws, "alice", &["update"]);
    (env, ws)
}

fn subjects(ws: &Path, range: &str) -> String {
    git(ws, &["log", "--format=%s", range])
}

#[test]
fn a_picked_commit_becomes_a_new_local_commit() {
    let (env, ws) = with_feature();
    commit_local(&env, &ws, "Source/b.cpp", "bee on main", "main b");
    let picked = git(&ws, &["rev-parse", "feature~2"]).trim().to_string();
    let out = env.ok(&ws, "alice", &["cherry-pick", &picked[..10]]);
    assert!(out.contains("feature a"), "{out}");
    assert_eq!(read(&ws, "Source/a.cpp"), "ONE\ntwo\nthree\n");
    assert!(!ws.join("Source/c.cpp").exists());
    assert_eq!(subjects(&ws, "origin/main..main"), "feature a\nmain b\n");
    let new = git(&ws, &["rev-parse", "main"]).trim().to_string();
    assert_ne!(new, picked, "a new commit, not the picked one");
    assert_eq!(
        git(&ws, &["rev-parse", "main~2"]).trim(),
        git(&ws, &["rev-parse", "origin/main"]).trim()
    );
    assert_eq!(
        git(&ws, &["log", "-1", "--format=%an"]),
        git(&ws, &["log", "-1", "--format=%an", &picked])
    );
    git(&ws, &["fsck", "--strict"]);
    let status = env.ok(&ws, "alice", &["status"]);
    assert!(status.contains("modified in a local commit"), "{status}");

    env.ok(&ws, "alice", &["push"]);
    let third = clone_with(&env, "third", &[]);
    assert_eq!(read(&third, "Source/a.cpp"), "ONE\ntwo\nthree\n");
}

#[test]
fn record_origin_adds_the_picked_id() {
    let (env, ws) = with_feature();
    let picked = git(&ws, &["rev-parse", "feature"]).trim().to_string();
    env.ok(&ws, "alice", &["cherry-pick", "-x", &picked]);
    let body = git(&ws, &["log", "-1", "--format=%B", "main"]);
    assert_eq!(
        body,
        format!("feature b\n\n(cherry picked from commit {picked})\n\n")
    );
}

#[test]
fn a_range_is_applied_oldest_first_and_branch_names_work() {
    let (env, ws) = with_feature();
    let out = env.ok(&ws, "alice", &["cherry-pick", "main..feature"]);
    assert_eq!(out.matches("] feature").count(), 3, "{out}");
    assert_eq!(
        subjects(&ws, "origin/main..main"),
        "feature b\nfeature c\nfeature a\n"
    );
    assert_eq!(read(&ws, "Source/c.cpp"), "cee");
    assert_eq!(read(&ws, "Source/b.cpp"), "bee2");
    git(&ws, &["fsck", "--strict"]);

    let (env, ws) = with_feature();
    env.ok(&ws, "alice", &["cherry-pick", "feature", "feature~2"]);
    assert_eq!(subjects(&ws, "origin/main..main"), "feature a\nfeature b\n");
    drop(env);
}

#[test]
fn a_commit_with_nothing_new_is_dropped() {
    let (env, ws) = with_feature();
    env.ok(&ws, "alice", &["cherry-pick", "feature~2"]);
    let out = env.ok(&ws, "alice", &["cherry-pick", "feature~2"]);
    assert!(out.contains("changes nothing here"), "{out}");
    assert_eq!(subjects(&ws, "origin/main..main"), "feature a\n");
}

fn conflicting() -> (Env, PathBuf) {
    let (env, ws) = with_feature();
    commit_local(&env, &ws, "Source/a.cpp", "mine\ntwo\nthree\n", "main a");
    (env, ws)
}

#[test]
fn a_conflict_stops_with_markers_and_continue_commits_the_resolution() {
    let (env, ws) = conflicting();
    let err = env.fails(&ws, "alice", &["cherry-pick", "main..feature"]);
    assert!(
        err.contains("could not apply")
            && err.contains("feature a")
            && err.contains("commit 1 of 3"),
        "{err}"
    );
    assert!(
        err.contains("pyn cherry-pick --continue") && err.contains("--skip"),
        "{err}"
    );
    assert!(read(&ws, "Source/a.cpp").contains("<<<<<<< HEAD\nmine\n"));
    assert!(!ws.join("Source/c.cpp").exists(), "the next commit waits");
    let status = env.ok(&ws, "alice", &["status"]);
    assert!(
        status.contains("cherry-picking") && status.contains("unmerged"),
        "{status}"
    );
    let refused = env.fails(&ws, "alice", &["cherry-pick", "feature"]);
    assert!(
        refused.contains("not concluded") && refused.contains("cherry-pick"),
        "{refused}"
    );
    let wrong = env.fails(&ws, "alice", &["pull", "--abort"]);
    assert!(wrong.contains("cherry-pick is in progress"), "{wrong}");

    assert!(
        env.fails(&ws, "alice", &["cherry-pick", "--continue"])
            .contains("unmerged")
    );
    write(&ws, "Source/a.cpp", "both\ntwo\nthree\n");
    env.ok(&ws, "alice", &["add", "Source/a.cpp"]);
    let out = env.ok(&ws, "alice", &["cherry-pick", "--continue"]);
    assert!(
        out.contains("feature c") && out.contains("feature b"),
        "{out}"
    );
    assert_eq!(
        subjects(&ws, "origin/main..main"),
        "feature b\nfeature c\nfeature a\nmain a\n"
    );
    assert_eq!(
        git(&ws, &["cat-file", "blob", "main~2:Source/a.cpp"]),
        "both\ntwo\nthree\n"
    );
    assert!(!env.ok(&ws, "alice", &["status"]).contains("cherry-picking"));
    git(&ws, &["fsck", "--strict"]);
    env.ok(&ws, "alice", &["push"]);
}

#[test]
fn skip_drops_the_stopped_commit_and_abort_puts_everything_back() {
    let (env, ws) = conflicting();
    env.fails(&ws, "alice", &["cherry-pick", "main..feature"]);
    env.ok(&ws, "alice", &["cherry-pick", "--skip"]);
    assert_eq!(
        subjects(&ws, "origin/main..main"),
        "feature b\nfeature c\nmain a\n"
    );
    assert_eq!(read(&ws, "Source/a.cpp"), "mine\ntwo\nthree\n");
    assert_eq!(read(&ws, "Source/c.cpp"), "cee");

    let (env, ws) = conflicting();
    let before = git(&ws, &["rev-parse", "main"]);
    env.fails(&ws, "alice", &["cherry-pick", "main..feature"]);
    write(&ws, "Source/a.cpp", "scribble\n");
    env.ok(&ws, "alice", &["add", "Source/a.cpp"]);
    let out = env.ok(&ws, "alice", &["cherry-pick", "--abort"]);
    assert!(out.contains("given up"), "{out}");
    assert_eq!(git(&ws, &["rev-parse", "main"]), before);
    assert_eq!(read(&ws, "Source/a.cpp"), "mine\ntwo\nthree\n");
    assert!(
        env.fails(&ws, "alice", &["cherry-pick", "--abort"])
            .contains("no cherry-pick")
    );
}

#[test]
fn an_exclusive_path_both_sides_changed_is_a_conflict_that_needs_the_lock() {
    let (env, ws) = seeded();
    env.server_branch(&ws, "alice", "feature");
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    commit_local(&env, &ws, "Content/m.umap", "map on feature", "feature map");
    env.ok(&ws, "alice", &["push"]);
    env.ok(&ws, "alice", &["switch", "main"]);
    env.ok(&ws, "alice", &["update"]);
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    commit_local(&env, &ws, "Content/m.umap", "map on main", "main map");
    env.ok(&ws, "alice", &["unlock", "Content/m.umap"]);

    let err = env.fails(&ws, "alice", &["cherry-pick", "feature"]);
    assert!(
        err.contains("CONFLICT (exclusive): Content/m.umap") && err.contains("pyn lock"),
        "{err}"
    );
    assert_eq!(read(&ws, "Content/m.umap"), "map on main");
    env.ok(
        &ws,
        "alice",
        &["checkout", "--theirs", "--", "Content/m.umap"],
    );
    assert_eq!(read(&ws, "Content/m.umap"), "map on feature");
    env.ok(&ws, "alice", &["add", "Content/m.umap"]);
    let err = env.fails(&ws, "alice", &["cherry-pick", "--continue"]);
    assert!(err.contains("pyn lock Content/m.umap"), "{err}");
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    env.ok(&ws, "alice", &["cherry-pick", "--continue"]);
    assert_eq!(
        subjects(&ws, "origin/main..main"),
        "feature map\nmain map\n"
    );
    env.ok(&ws, "alice", &["push"]);
}

#[test]
fn an_exclusive_path_only_the_picked_commit_changed_is_taken() {
    let (env, ws) = seeded();
    env.server_branch(&ws, "alice", "feature");
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    commit_local(&env, &ws, "Content/m.umap", "map on feature", "feature map");
    env.ok(&ws, "alice", &["push"]);
    env.ok(&ws, "alice", &["switch", "main"]);
    env.ok(&ws, "alice", &["update"]);
    commit_local(&env, &ws, "Source/b.cpp", "bee on main", "main b");
    env.ok(&ws, "alice", &["cherry-pick", "feature"]);
    assert_eq!(read(&ws, "Content/m.umap"), "map on feature");
    let err = env.fails(&ws, "alice", &["push"]);
    assert!(err.contains("lock required"), "{err}");
}

const POLICY: &str = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\"]\n";

/// How many requests since the last look were for `route`.
fn requests(env: &Env, route: &str) -> usize {
    let asked = env.take_requests();
    asked.iter().filter(|r| r.ends_with(route)).count()
}

#[test]
fn a_new_file_the_published_policy_shares_conflicts_by_content() {
    let (env, ws) = seeded();
    env.seed("alice", ".pyn/pyn.toml", POLICY, None);
    env.ok(&ws, "alice", &["pull"]);
    let path = "Source/new.cpp";
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    commit_local(&env, &ws, path, "theirs\n", "topic adds it");
    env.ok(&ws, "alice", &["switch", "main"]);
    commit_local(&env, &ws, path, "ours\n", "main adds it");

    env.take_requests();
    let err = env.fails(&ws, "alice", &["cherry-pick", "topic"]);
    assert!(
        err.contains(&format!("CONFLICT (content): Merge conflict in {path}\n")),
        "{err}"
    );
    assert!(
        !err.contains("exclusive") && !err.contains("pyn lock"),
        "{err}"
    );
    assert_eq!(requests(&env, "/policy"), 0, "the policy file decides");
    let marked = read(&ws, path);
    assert!(marked.contains("<<<<<<< HEAD\nours\n"), "{marked}");
    assert!(marked.contains("=======\ntheirs\n>>>>>>> "), "{marked}");

    write(&ws, path, "both\n");
    env.ok(&ws, "alice", &["add", path]);
    env.ok(&ws, "alice", &["cherry-pick", "--continue"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(read(&clone_with(&env, "third", &[]), path), "both\n");
}

/// Commits the same text in each of `paths`.
fn commit_all(env: &Env, ws: &Path, paths: &[&str], text: &str, message: &str) {
    for path in paths {
        write(ws, path, text);
    }
    env.ok(ws, "alice", &[&["add"], paths].concat());
    env.ok(ws, "alice", &["commit", "-m", message]);
}

#[test]
fn with_no_policy_file_the_initial_policy_gives_new_files_their_mode() {
    let (env, ws) = seeded();
    let (shared, exclusive) = ("Source/new.cpp", "Content/new.obj");
    let both = [shared, exclusive];
    commit_all(&env, &ws, &both, "one\ntwo\nthree\n", "new files");
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    commit_all(&env, &ws, &both, "ONE\ntwo\nthree\n", "first line");
    env.ok(&ws, "alice", &["switch", "main"]);
    commit_all(&env, &ws, &both, "one\ntwo\nTHREE\n", "last line");

    env.take_requests();
    let err = env.fails(&ws, "alice", &["cherry-pick", "topic"]);
    assert!(
        err.contains(&format!("CONFLICT (exclusive): {exclusive}")) && err.contains("pyn lock"),
        "{err}"
    );
    assert!(!err.contains(shared), "{err}");
    assert_eq!(requests(&env, "/policy"), 1, "asked once for both files");
    assert_eq!(read(&ws, shared), "ONE\ntwo\nTHREE\n");
    assert_eq!(read(&ws, exclusive), "one\ntwo\nTHREE\n");

    env.ok(&ws, "alice", &["checkout", "--theirs", "--", exclusive]);
    env.ok(&ws, "alice", &["add", exclusive]);
    let err = env.fails(&ws, "alice", &["cherry-pick", "--continue"]);
    assert!(err.contains(&format!("pyn lock {exclusive}")), "{err}");
    env.ok(&ws, "alice", &["lock", exclusive]);
    env.ok(&ws, "alice", &["cherry-pick", "--continue"]);
    env.ok(&ws, "alice", &["push"]);
}

#[test]
fn a_file_that_only_the_servers_policy_file_shares_is_picked_without_a_lock() {
    let (env, ws) = seeded();
    let path = "Source/new.cpp";
    commit_local(&env, &ws, path, "one\ntwo\nthree\n", "new file");
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    commit_local(&env, &ws, path, "ONE\ntwo\nthree\n", "first line");
    env.ok(&ws, "alice", &["switch", "main"]);
    commit_local(&env, &ws, path, "one\ntwo\nTHREE\n", "last line");
    env.seed("alice", ".pyn/pyn.toml", POLICY, None);

    let pick = ["cherry-pick", "topic"];
    stops_on_exclusive(&env, &ws, &pick, (path, "one\ntwo\nTHREE\n"));
    env.ok(&ws, "alice", &["checkout", "--theirs", "--", path]);
    env.ok(&ws, "alice", &["add", path]);
    env.ok(&ws, "alice", &["cherry-pick", "--continue"]);
    env.ok(&ws, "alice", &["pull", "--no-rebase"]);
    env.ok(&ws, "alice", &["push"]);
    let fresh = clone_with(&env, "third", &[]);
    assert_eq!(read(&fresh, path), "ONE\ntwo\nthree\n");
}

/// A new branch is judged by the policy at the commit it starts from, here one that has the map exclusive: no lock is to
/// be had for it once `main` shares it, so the branch has to go onto the newer policy first.
#[test]
fn a_pick_onto_an_older_policy_of_a_file_the_server_shares_by_now_names_the_rebase() {
    let (env, ws) = seeded();
    let path = "Content/m.umap";
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    commit_local(&env, &ws, path, "topic\n", "topic edits it");
    env.ok(&ws, "alice", &["switch", "main"]);
    env.ok(&ws, "alice", &["switch", "-c", "feature"]);
    commit_local(&env, &ws, path, "feature\n", "feature edits it");
    env.seed("alice", ".pyn/pyn.toml", SHARE_ALL, None);

    let pick = ["cherry-pick", "topic"];
    stops_on_exclusive(&env, &ws, &pick, (path, "feature\n"));
    env.ok(&ws, "alice", &["checkout", "--theirs", "--", path]);
    env.ok(&ws, "alice", &["add", path]);
    let refused = env.fails(&ws, "alice", &["cherry-pick", "--continue"]);
    assert!(refused.contains("pyn rebase origin/main"), "{refused}");

    env.ok(&ws, "alice", &["cherry-pick", "--abort"]);
    env.ok(&ws, "alice", &["fetch"]);
    env.ok(&ws, "alice", &["rebase", "origin/main"]);
    let err = env.fails(&ws, "alice", &pick);
    assert!(err.contains("CONFLICT (content)"), "{err}");
    write(&ws, path, "both\n");
    env.ok(&ws, "alice", &["add", path]);
    env.ok(&ws, "alice", &["cherry-pick", "--continue"]);
    env.ok(
        &ws,
        "alice",
        &["push", "--set-upstream", "origin", "feature"],
    );
    let fresh = clone_with(&env, "third", &[]);
    env.ok(&fresh, "alice", &["switch", "feature"]);
    assert_eq!(read(&fresh, path), "both\n");
}

#[test]
fn a_new_file_is_exclusive_when_only_the_picked_commit_has_a_policy_file() {
    let (env, ws) = seeded();
    let path = "Source/new.cpp";
    commit_local(&env, &ws, path, "one\ntwo\nthree\n", "new file");
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    // In the picked commit itself, so the policy it brings must not pass for the branch's own.
    write(&ws, ".pyn/pyn.toml", POLICY);
    env.ok(&ws, "alice", &["add", ".pyn/pyn.toml"]);
    commit_local(&env, &ws, path, "ONE\ntwo\nthree\n", "policy and edit");
    env.ok(&ws, "alice", &["switch", "main"]);
    commit_local(&env, &ws, path, "one\ntwo\nTHREE\n", "main edit");

    let err = env.fails(&ws, "alice", &["cherry-pick", "topic"]);
    assert!(
        err.contains(&format!("CONFLICT (exclusive): {path}")),
        "{err}"
    );
    assert_eq!(read(&ws, path), "one\ntwo\nTHREE\n");
}

pub const NEW: &str = "Content/new.obj";
pub const SHARE_ALL: &str = "[meta]\ndefault = \"shared\"\n";

/// A server whose first policy file shares everything, and a workspace cloned from it.
fn sharing_all() -> (Env, PathBuf) {
    let env = start();
    env.seed("alice", ".pyn/pyn.toml", SHARE_ALL, None);
    let ws = clone_with(&env, "ws", &["--local-store"]);
    (env, ws)
}

/// Gives the server of [`sharing_all`] a second policy, under which `Content/` is exclusive.
fn make_content_exclusive(env: &Env) {
    env.ok(&env.dir("seed"), "alice", &["lock", ".pyn/pyn.toml"]);
    env.seed("alice", ".pyn/pyn.toml", POLICY, Some(1));
}

/// `topic` adds `NEW` under a policy that shares it; the server's `main` has since made it exclusive and added its own.
pub fn exclusive_on_the_servers_main() -> (Env, PathBuf) {
    let (env, ws) = sharing_all();
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    commit_local(&env, &ws, NEW, "topic\n", "topic adds it");
    make_content_exclusive(&env);
    env.seed("alice", NEW, "main\n", None);
    env.ok(&ws, "alice", &["fetch"]);
    (env, ws)
}

/// Publishes `NEW`, exclusive by the initial policy, on the server branch `feature` and goes back to `main`.
fn publish_on_feature(env: &Env, ws: &Path) {
    env.server_branch(ws, "alice", "feature");
    commit_local(env, ws, NEW, "feature\n", "feature adds it");
    env.ok(ws, "alice", &["push"]);
    env.ok(ws, "alice", &["switch", "main"]);
}

/// Commits a policy file that shares everything, then a version of `path` that only this branch has.
pub fn add_under_a_sharing_policy(env: &Env, ws: &Path, path: &str) {
    commit_local(env, ws, ".pyn/pyn.toml", SHARE_ALL, "share all");
    commit_local(env, ws, path, "main\n", "main adds it");
}

/// `main` adds `NEW` under an unpublished policy that shares it; it is exclusive on the server's `feature`.
pub fn exclusive_on_the_servers_feature() -> (Env, PathBuf) {
    let (env, ws) = seeded();
    publish_on_feature(&env, &ws);
    add_under_a_sharing_policy(&env, &ws, NEW);
    (env, ws)
}

/// Runs a replay that must stop on `path` as an exclusive file, with `ours` left in the working tree.
pub fn stops_on_exclusive(env: &Env, ws: &Path, args: &[&str], (path, ours): (&str, &str)) {
    let err = env.fails(ws, "alice", args);
    assert!(
        err.contains(&format!("CONFLICT (exclusive): {path}")) && err.contains("pyn lock"),
        "{err}"
    );
    assert!(!err.contains("CONFLICT (content)"), "{err}");
    assert_eq!(read(ws, path), ours, "no markers");
}

#[test]
fn a_new_file_the_picked_server_commit_lists_as_exclusive_needs_the_lock() {
    let (env, ws) = exclusive_on_the_servers_main();
    let pick = ["cherry-pick", "origin/main"];
    stops_on_exclusive(&env, &ws, &pick, (NEW, "topic\n"));
    write(&ws, NEW, "both\n");
    env.ok(&ws, "alice", &["add", NEW]);
    let err = env.fails(&ws, "alice", &["cherry-pick", "--continue"]);
    assert!(err.contains(&format!("pyn lock {NEW}")), "{err}");
}

#[test]
fn an_unpublished_policy_does_not_share_a_file_the_picked_server_commit_lists() {
    let (env, ws) = exclusive_on_the_servers_feature();
    let pick = ["cherry-pick", "origin/feature"];
    stops_on_exclusive(&env, &ws, &pick, (NEW, "main\n"));
}

#[test]
fn a_file_only_a_merged_server_branch_lists_is_exclusive() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    commit_local(&env, &ws, NEW, "topic\n", "topic adds it");
    env.ok(&ws, "alice", &["switch", "main"]);
    publish_on_feature(&env, &ws);
    env.ok(&ws, "alice", &["merge", "origin/feature"]);
    commit_local(&env, &ws, ".pyn/pyn.toml", SHARE_ALL, "share all");
    stops_on_exclusive(&env, &ws, &["cherry-pick", "topic"], (NEW, "feature\n"));
}

#[test]
fn where_the_listings_of_the_two_sides_disagree_the_later_policy_decides() {
    let (env, ws) = sharing_all();
    env.server_branch(&ws, "alice", "feature");
    env.ok(&ws, "alice", &["switch", "main"]);
    commit_local(&env, &ws, NEW, "one\ntwo\nthree\n", "new file");
    env.ok(&ws, "alice", &["push"]);
    // `feature` builds on the commit that lists the file as shared, which its own server branch does not have.
    env.ok(&ws, "alice", &["switch", "feature"]);
    env.ok(&ws, "alice", &["merge", "origin/main"]);
    let ours = "ONE\ntwo\nthree\n";
    commit_local(&env, &ws, NEW, ours, "first line");
    make_content_exclusive(&env);
    env.ok(&ws, "alice", &["switch", "main"]);
    env.ok(&ws, "alice", &["pull"]);
    commit_local(&env, &ws, NEW, "one\ntwo\nTHREE\n", "last line");
    env.ok(&ws, "alice", &["switch", "feature"]);
    stops_on_exclusive(&env, &ws, &["cherry-pick", "main"], (NEW, ours));
}

/// `NEW` is shared at the published tip of `topic`; local `main` builds on the later policy that makes it exclusive.
/// Each branch changes another line of it, and the workspace ends on `topic`.
fn shared_here_exclusive_later(topic: &str, main: &str) -> (Env, PathBuf) {
    let (env, ws) = sharing_all();
    commit_local(&env, &ws, NEW, "one\ntwo\nthree\n", "new file");
    env.ok(&ws, "alice", &["push"]);
    env.server_branch(&ws, "alice", "topic");
    commit_local(&env, &ws, NEW, topic, "topic edit");
    make_content_exclusive(&env);
    env.ok(&ws, "alice", &["switch", "main"]);
    env.ok(&ws, "alice", &["pull"]);
    commit_local(&env, &ws, NEW, main, "main edit");
    env.ok(&ws, "alice", &["switch", "topic"]);
    (env, ws)
}

#[test]
fn a_later_policy_on_the_picked_side_takes_a_file_out_of_sharing() {
    let ours = "ONE\ntwo\nthree\n";
    let (env, ws) = shared_here_exclusive_later(ours, "one\ntwo\nTHREE\n");
    stops_on_exclusive(&env, &ws, &["cherry-pick", "main"], (NEW, ours));
}

#[test]
fn a_later_policy_on_the_new_base_takes_a_file_out_of_sharing_in_a_rebase() {
    let main = "one\ntwo\nTHREE\n";
    let (env, ws) = shared_here_exclusive_later("ONE\ntwo\nthree\n", main);
    stops_on_exclusive(&env, &ws, &["rebase", "main"], (NEW, main));
}

#[test]
fn a_later_policy_on_the_reverted_side_takes_a_file_out_of_sharing() {
    let ours = "ONE\ntwo\nTHREE\n";
    let (env, ws) = shared_here_exclusive_later(ours, "one\ntwo\nTHREE\n");
    stops_on_exclusive(&env, &ws, &["revert", "main"], (NEW, ours));
}

#[test]
fn a_later_policy_merged_into_the_branch_counts_for_the_next_merge() {
    let ours = "ONE\ntwo\nthree\n";
    let (env, ws) = shared_here_exclusive_later(ours, "one\ntwo\nTHREE\n");
    env.ok(&ws, "alice", &["switch", "-c", "other", "topic~1"]);
    commit_local(&env, &ws, NEW, "one\ntwo\nTHREE\n", "other edit");
    env.ok(&ws, "alice", &["switch", "topic"]);
    // The policy arrives through the second parent of the merge commit.
    env.ok(&ws, "alice", &["merge", "origin/main"]);
    let out = env.run(&ws, "alice", &["merge", "other"]);
    let said = String::from_utf8_lossy(&out.stdout);
    let line = format!("CONFLICT (exclusive): {NEW}");
    assert!(!out.status.success() && said.contains(&line), "{out:?}");
    assert_eq!(read(&ws, NEW), ours, "no markers");
}

#[test]
fn a_later_policy_merged_into_the_branch_counts_for_the_next_pull() {
    let (env, ws) = sharing_all();
    commit_local(&env, &ws, NEW, "one\ntwo\nthree\n", "new file");
    env.ok(&ws, "alice", &["push"]);
    env.server_branch(&ws, "alice", "topic");
    // Published to `topic` by another workspace while the file is still shared.
    let other = clone_with(&env, "other", &["--local-store"]);
    env.ok(&other, "alice", &["switch", "topic"]);
    commit_local(&env, &other, NEW, "one\ntwo\nTHREE\n", "other edit");
    env.ok(&other, "alice", &["push"]);
    make_content_exclusive(&env);
    env.ok(&ws, "alice", &["fetch"]);
    env.ok(&ws, "alice", &["merge", "origin/main"]);
    let ours = "ONE\ntwo\nthree\n";
    commit_local(&env, &ws, NEW, ours, "topic edit");
    stops_on_exclusive(&env, &ws, &["pull"], (NEW, ours));
}

#[test]
fn each_picked_commit_is_judged_by_its_own_server_commit() {
    let (env, ws) = exclusive_on_the_servers_feature();
    // No listing has this file, so the policy file shares it; only `origin/feature` lists the next commit's.
    let path = "Source/new.cpp";
    commit_local(&env, &ws, path, "one\ntwo\nthree\n", "new file");
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    commit_local(&env, &ws, path, "ONE\ntwo\nthree\n", "first line");
    env.ok(&ws, "alice", &["switch", "main"]);
    commit_local(&env, &ws, path, "one\ntwo\nTHREE\n", "last line");
    let pick = ["cherry-pick", "topic", "origin/feature"];
    stops_on_exclusive(&env, &ws, &pick, (NEW, "main\n"));
    assert_eq!(read(&ws, path), "ONE\ntwo\nTHREE\n");
}

#[test]
fn a_file_the_picked_commit_renames_in_case_has_the_mode_of_its_old_name() {
    let (env, ws) = exclusive_on_the_servers_feature();
    let renamed = "Content/New.obj";
    env.ok(&ws, "alice", &["switch", "feature"]);
    env.ok(&ws, "alice", &["lock", NEW]);
    env.ok(&ws, "alice", &["mv", NEW, renamed]);
    commit_local(&env, &ws, renamed, "renamed\n", "rename and edit");
    env.ok(&ws, "alice", &["switch", "main"]);
    // Stands in for a disk that ignores case, where the two names are one file.
    let probed = ws.join(".pyn/local_only/state/case_insensitive");
    std::fs::write(probed, "true").unwrap();
    let pick = ["cherry-pick", "feature"];
    stops_on_exclusive(&env, &ws, &pick, (renamed, "main\n"));
}

#[test]
fn each_listing_is_requested_once_for_all_picked_commits() {
    let (env, ws) = seeded();
    let path = "Source/new.cpp";
    let edit = |text: &str| commit_local(&env, &ws, path, text, "edit");
    env.server_branch(&ws, "alice", "feature");
    edit("1\n2\n3\n4\n5\n");
    env.ok(&ws, "alice", &["push"]);
    edit("ONE\n2\n3\n4\n5\n");
    edit("ONE\n2\nTHREE\n4\n5\n");
    env.ok(&ws, "alice", &["switch", "main"]);
    edit("1\n2\n3\n4\nFIVE\n");

    env.take_requests();
    let pick = ["cherry-pick", "origin/feature..feature"];
    env.ok(&ws, "alice", &pick);
    assert_eq!(
        requests(&env, "/snapshot"),
        2,
        "one of the published tip, one of origin/feature"
    );
    assert_eq!(read(&ws, path), "ONE\n2\nTHREE\n4\nFIVE\n");
}

#[test]
fn local_edits_and_staged_changes_stop_it_before_anything_changes() {
    let (env, ws) = with_feature();
    write(&ws, "Source/a.cpp", "edited\n");
    let err = env.fails(&ws, "alice", &["cherry-pick", "feature~2"]);
    assert!(err.contains("local changes"), "{err}");
    assert_eq!(subjects(&ws, "origin/main..main"), "");
    env.ok(&ws, "alice", &["checkout", "--", "Source/a.cpp"]);

    write(&ws, "Source/b.cpp", "staged\n");
    env.ok(&ws, "alice", &["add", "Source/b.cpp"]);
    let err = env.fails(&ws, "alice", &["cherry-pick", "feature~2"]);
    assert!(err.contains("staged changes"), "{err}");
}

#[test]
fn what_a_workspace_cannot_do_is_refused_by_name() {
    let (env, ws) = with_feature();
    for flag in ["-n", "-s", "--quit"] {
        let args: Vec<&str> = if flag == "--quit" {
            vec!["cherry-pick", flag]
        } else {
            vec!["cherry-pick", flag, "feature"]
        };
        let err = env.fails(&ws, "alice", &args);
        assert!(
            err.contains(flag) && err.contains("git repository"),
            "{flag}: {err}"
        );
    }
    let err = env.fails(&ws, "alice", &["cherry-pick", "-m", "1", "feature"]);
    assert!(
        err.contains("-m") && err.contains("git repository"),
        "{err}"
    );
    let err = env.fails(&ws, "alice", &["cherry-pick", "nosuchbranch"]);
    assert!(err.contains("bad revision"), "{err}");
    assert!(
        env.fails(&ws, "alice", &["cherry-pick", "--continue"])
            .contains("no cherry-pick")
    );
    assert_eq!(subjects(&ws, "origin/main..main"), "");
}
