//! Local branches in the store of a `local_store` workspace, which behave as git's do: independent of the server's
//! branches, switchable offline with unpublished commits, and tied to a server branch only by their upstream. Real git
//! reads the store as an oracle for semantics only.

use crate::common;

use std::path::{Path, PathBuf};
use std::process::Command;

use common::{Env, REPO, start};

fn store(ws: &Path) -> PathBuf {
    ws.join(".pyn/local_only/store")
}

fn git(ws: &Path, args: &[&str]) -> String {
    let out = Command::new(crate::gitsrv::program("git"))
        .arg("--git-dir")
        .arg(store(ws))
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

fn config(ws: &Path) -> String {
    std::fs::read_to_string(store(ws).join("config")).unwrap()
}

fn seeded() -> (Env, PathBuf) {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one", None);
    env.seed("alice", "Source/b.cpp", "bee", None);
    let ws = cloned(&env, "ws");
    (env, ws)
}

fn cloned(env: &Env, name: &str) -> PathBuf {
    let (source, ws) = (env.source(REPO), env.dir(name));
    let args = ["clone", "--local-store", &source, ws.to_str().unwrap()];
    env.ok(&env.dir("home"), "alice", &args);
    pyn_git::canonicalize(&ws).unwrap()
}

fn read(ws: &Path, path: &str) -> String {
    std::fs::read_to_string(ws.join(path)).unwrap()
}

fn commit(env: &Env, ws: &Path, path: &str, text: &str, message: &str) {
    std::fs::write(ws.join(path), text).unwrap();
    env.ok(ws, "alice", &["add", path]);
    env.ok(ws, "alice", &["commit", "-m", message]);
}

fn server_branch(env: &Env, name: &str) {
    env.ok(&env.dir("seed"), "alice", &["branch", name]);
}

fn same_as_git(env: &Env, ws: &Path, args: &[&str]) {
    let ours = env.ok(ws, "alice", args);
    assert_eq!(ours, git(ws, args), "pyn {args:?}");
}

#[test]
fn fetch_stores_every_server_branch_without_making_local_ones() {
    let (env, ws) = seeded();
    server_branch(&env, "feature");
    env.ok(&ws, "alice", &["fetch"]);
    assert_eq!(env.ok(&ws, "alice", &["branch"]), "* main\n");
    same_as_git(&env, &ws, &["branch", "-a"]);
    same_as_git(&env, &ws, &["branch", "-r"]);
    assert!(
        env.ok(&ws, "alice", &["branch", "-r"])
            .contains("origin/feature")
    );
    assert_eq!(
        git(&ws, &["rev-parse", "origin/feature"]),
        git(&ws, &["rev-parse", "origin/main"])
    );
}

#[test]
fn switching_to_a_remote_branch_creates_a_local_one_that_follows_it() {
    let (env, ws) = seeded();
    server_branch(&env, "feature");
    env.ok(&ws, "alice", &["fetch"]);
    env.ok(&ws, "alice", &["switch", "feature"]);
    assert_eq!(git(&ws, &["config", "branch.feature.remote"]), "origin\n");
    assert_eq!(
        git(&ws, &["config", "branch.feature.merge"]),
        "refs/heads/feature\n"
    );
    assert_eq!(
        git(&ws, &["rev-parse", "feature"]),
        git(&ws, &["rev-parse", "origin/feature"])
    );
    same_as_git(&env, &ws, &["branch", "-a"]);
    assert_eq!(
        env.ok(&ws, "alice", &["branch", "--show-current"]),
        "feature\n"
    );
}

#[test]
fn a_branch_the_store_has_not_seen_is_fetched_by_checkout() {
    let (env, ws) = seeded();
    server_branch(&env, "late");
    env.ok(&ws, "alice", &["checkout", "late"]);
    assert_eq!(
        env.ok(&ws, "alice", &["branch", "--show-current"]),
        "late\n"
    );
    assert!(git(&ws, &["rev-parse", "origin/late"]).trim().len() > 10);
    let err = env.fails(&ws, "alice", &["switch", "nowhere"]);
    assert!(err.contains("invalid reference"), "{err}");
}

#[test]
fn a_local_only_branch_is_made_and_used_without_the_server() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    commit(&env, &ws, "Source/a.cpp", "topic one", "on topic");
    same_as_git(&env, &ws, &["branch"]);
    assert!(git(&ws, &["for-each-ref", "refs/remotes/origin/topic"]).is_empty());
    assert!(!config(&ws).contains("topic"));
}

#[test]
fn a_local_only_branch_has_no_upstream_to_push_to() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    commit(&env, &ws, "Source/a.cpp", "topic one", "on topic");
    let err = env.fails(&ws, "alice", &["push"]);
    assert!(err.contains("has no upstream branch"), "{err}");
    assert!(err.contains("--set-upstream origin topic"), "{err}");
    let err = env.fails(&ws, "alice", &["pull"]);
    assert!(err.contains("no tracking information"), "{err}");
    let err = env.fails(&ws, "alice", &["update"]);
    assert!(err.contains("not on the server"), "{err}");
}

#[test]
fn switching_keeps_unpublished_commits_and_carries_unrelated_changes() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["branch", "other"]);
    commit(&env, &ws, "Source/a.cpp", "main two", "main work");
    std::fs::write(ws.join("Source/b.cpp"), "dirty bee").unwrap();
    env.ok(&ws, "alice", &["switch", "other"]);
    assert_eq!(read(&ws, "Source/a.cpp"), "one");
    assert_eq!(read(&ws, "Source/b.cpp"), "dirty bee");
    env.ok(&ws, "alice", &["switch", "main"]);
    assert_eq!(read(&ws, "Source/a.cpp"), "main two");
    assert_eq!(
        git(&ws, &["rev-list", "--count", "origin/main..main"]),
        "1\n"
    );
}

#[test]
fn a_switch_that_would_overwrite_a_local_change_is_refused() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    commit(&env, &ws, "Source/a.cpp", "topic one", "on topic");
    env.ok(&ws, "alice", &["switch", "main"]);
    std::fs::write(ws.join("Source/a.cpp"), "dirty").unwrap();
    let err = env.fails(&ws, "alice", &["switch", "topic"]);
    assert!(err.contains("would be overwritten"), "{err}");
    assert_eq!(read(&ws, "Source/a.cpp"), "dirty");
    env.ok(&ws, "alice", &["switch", "--force", "topic"]);
    assert_eq!(read(&ws, "Source/a.cpp"), "topic one");
}

#[test]
fn branches_are_listed_created_renamed_and_deleted_like_git() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["branch", "one"]);
    env.ok(&ws, "alice", &["branch", "two", "one"]);
    same_as_git(&env, &ws, &["branch"]);
    env.ok(&ws, "alice", &["branch", "-m", "two", "three"]);
    same_as_git(&env, &ws, &["branch"]);
    let out = env.ok(&ws, "alice", &["branch", "-d", "one"]);
    assert!(out.starts_with("Deleted branch one (was "), "{out}");
    same_as_git(&env, &ws, &["branch"]);
    let err = env.fails(&ws, "alice", &["branch", "-d", "main"]);
    assert!(err.contains("cannot delete branch"), "{err}");
    let err = env.fails(&ws, "alice", &["branch", "three"]);
    assert!(err.contains("already exists"), "{err}");
    env.ok(&ws, "alice", &["branch", "d/x"]);
    let err = env.fails(&ws, "alice", &["branch", "d"]);
    assert!(err.contains("cannot lock ref 'refs/heads/d'"), "{err}");
    assert!(!err.contains("reflog"), "{err}");
}

#[test]
fn an_unmerged_branch_needs_a_capital_d() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    commit(&env, &ws, "Source/a.cpp", "topic one", "on topic");
    env.ok(&ws, "alice", &["switch", "main"]);
    let err = env.fails(&ws, "alice", &["branch", "-d", "topic"]);
    assert!(err.contains("not fully merged"), "{err}");
    env.ok(&ws, "alice", &["branch", "-D", "topic"]);
    assert_eq!(env.ok(&ws, "alice", &["branch"]), "* main\n");
}

#[test]
fn the_upstream_follows_git_config_and_shows_in_status() {
    let (env, ws) = seeded();
    server_branch(&env, "feature");
    env.ok(&ws, "alice", &["fetch"]);
    env.ok(&ws, "alice", &["branch", "mine", "origin/feature"]);
    assert_eq!(
        git(&ws, &["config", "branch.mine.merge"]),
        "refs/heads/feature\n"
    );
    env.ok(&ws, "alice", &["branch", "--unset-upstream", "mine"]);
    assert!(!config(&ws).contains("\"mine\""));
    env.ok(&ws, "alice", &["branch", "-u", "origin/feature", "mine"]);
    env.ok(&ws, "alice", &["switch", "mine"]);
    commit(&env, &ws, "Source/a.cpp", "mine one", "mine work");
    let out = env.ok(&ws, "alice", &["status", "--short", "--branch"]);
    assert!(
        out.starts_with("## mine...origin/feature [ahead 1]"),
        "{out}"
    );
}

#[test]
fn a_tracking_branch_is_pushed_to_the_branch_it_follows() {
    let (env, ws) = seeded();
    server_branch(&env, "feature");
    env.ok(&ws, "alice", &["switch", "feature"]);
    commit(&env, &ws, "Source/a.cpp", "feature one", "feature work");
    env.ok(&ws, "alice", &["switch", "main"]);
    let out = env.ok(&ws, "alice", &["push", "origin", "feature"]);
    assert!(out.contains("feature -> feature"), "{out}");
    assert_eq!(
        git(&ws, &["rev-parse", "feature"]),
        git(&ws, &["rev-parse", "origin/feature"])
    );
    assert_eq!(
        env.ok(&ws, "alice", &["branch", "--show-current"]),
        "main\n"
    );
}

#[test]
fn a_server_branch_is_deleted_through_push() {
    let (env, ws) = seeded();
    server_branch(&env, "gone");
    server_branch(&env, "gone2");
    env.ok(&ws, "alice", &["fetch"]);
    let out = env.ok(&ws, "alice", &["push", "--delete", "gone"]);
    assert!(out.contains(" - [deleted]         gone"), "{out}");
    env.ok(&ws, "alice", &["push", "origin", ":gone2"]);
    let listed = env.ok(&env.dir("seed"), "alice", &["branch"]);
    assert_eq!(listed, "* main\n", "{listed}");
    same_as_git(&env, &ws, &["branch", "-r"]);
    let err = env.fails(&ws, "alice", &["push", "--delete", "gone"]);
    assert!(err.contains("remote ref does not exist"), "{err}");
}

#[test]
fn branches_made_on_the_server_by_the_web_flow_stay_server_side_without_a_store() {
    let (env, _) = seeded();
    let plain = env.dir("plain");
    env.ok(
        &env.dir("home"),
        "alice",
        &[
            "clone",
            "--no-local-store",
            &env.source(REPO),
            plain.to_str().unwrap(),
        ],
    );
    env.ok(&plain, "alice", &["branch", "direct"]);
    assert!(
        env.ok(&env.dir("seed"), "alice", &["branch"])
            .contains("direct")
    );
}

fn writable(ws: &Path, path: &str) -> bool {
    !std::fs::metadata(ws.join(path))
        .unwrap()
        .permissions()
        .readonly()
}

#[test]
fn unpublished_content_takes_its_mode_from_the_policy_at_that_commit() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    std::fs::create_dir_all(ws.join("Assets")).unwrap();
    commit(&env, &ws, "Assets/x.bin", "bits", "asset");
    commit(
        &env,
        &ws,
        ".pyn/pyn.toml",
        "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Assets/\"]\n",
        "policy",
    );
    env.ok(&ws, "alice", &["switch", "main"]);
    assert!(!ws.join("Assets/x.bin").exists());
    env.ok(&ws, "alice", &["switch", "topic"]);
    assert!(
        !writable(&ws, "Assets/x.bin"),
        "an exclusive path is read-only without its lock"
    );
    assert!(writable(&ws, "Source/a.cpp"));
    let status = env.ok(&ws, "alice", &["status"]);
    let row = status.lines().find(|l| l.contains("Assets/x.bin")).unwrap();
    assert!(row.contains("exclusive"), "{status}");
}

#[test]
fn a_policy_that_makes_a_new_path_shared_leaves_it_writable() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    std::fs::create_dir_all(ws.join("Notes")).unwrap();
    commit(&env, &ws, "Notes/n.txt", "words", "note");
    commit(
        &env,
        &ws,
        ".pyn/pyn.toml",
        "[meta]\ndefault = \"exclusive\"\n[shared]\npaths = [\"Notes/\", \"Source/\"]\n",
        "policy",
    );
    env.ok(&ws, "alice", &["switch", "main"]);
    env.ok(&ws, "alice", &["switch", "topic"]);
    assert!(writable(&ws, "Notes/n.txt"));
}

#[test]
fn pushing_a_local_only_branch_creates_it_on_the_server() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    commit(&env, &ws, "Source/a.cpp", "topic one", "on topic");
    commit(&env, &ws, "Source/b.cpp", "topic bee", "more on topic");
    let out = env.ok(&ws, "alice", &["push", "-u", "origin", "topic"]);
    assert!(out.contains(" * [new branch]      topic -> topic"), "{out}");
    assert!(
        out.contains("branch 'topic' set up to track 'origin/topic'."),
        "{out}"
    );
    assert_eq!(
        git(&ws, &["rev-parse", "topic"]),
        git(&ws, &["rev-parse", "origin/topic"])
    );
    assert_eq!(
        git(&ws, &["config", "branch.topic.merge"]),
        "refs/heads/topic\n"
    );
    let listed = env.ok(&env.dir("seed"), "alice", &["branch"]);
    assert!(listed.contains("topic"), "{listed}");
    assert_eq!(env.ok(&ws, "alice", &["push"]), "Everything up-to-date\n");

    commit(&env, &ws, "Source/a.cpp", "topic two", "third");
    let out = env.ok(&ws, "alice", &["push"]);
    assert!(out.contains("topic -> topic"), "{out}");
    assert!(!out.contains("[new branch]"), "{out}");
    let status = env.ok(&ws, "alice", &["status", "--short", "--branch"]);
    assert!(status.starts_with("## topic...origin/topic\n"), "{status}");
}

#[test]
fn a_branch_can_be_published_under_another_name() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    commit(&env, &ws, "Source/a.cpp", "topic one", "on topic");
    let out = env.ok(&ws, "alice", &["push", "origin", "topic:renamed"]);
    assert!(
        out.contains(" * [new branch]      topic -> renamed"),
        "{out}"
    );
    assert_eq!(
        git(&ws, &["rev-parse", "origin/renamed"]),
        git(&ws, &["rev-parse", "topic"])
    );
    let err = env.fails(&ws, "alice", &["pull"]);
    assert!(err.contains("no tracking information"), "{err}");
}

#[test]
fn a_new_branch_with_no_commit_of_its_own_is_made_on_the_server() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["branch", "empty"]);
    let out = env.ok(&ws, "alice", &["push", "origin", "empty"]);
    assert!(out.contains(" * [new branch]      empty -> empty"), "{out}");
    let out = env.ok(&ws, "alice", &["push", "origin", "empty"]);
    assert_eq!(out, "Everything up-to-date\n");
}

#[test]
fn a_published_branch_can_be_fetched_by_another_clone_and_deleted_again() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["switch", "-c", "shared"]);
    commit(&env, &ws, "Source/a.cpp", "from one", "one");
    env.ok(&ws, "alice", &["push", "-u", "origin", "shared"]);
    let other = cloned(&env, "other");
    env.ok(&other, "alice", &["switch", "shared"]);
    assert_eq!(read(&other, "Source/a.cpp"), "from one");
    env.ok(&ws, "alice", &["push", "--delete", "shared"]);
    assert!(
        !env.ok(&env.dir("seed"), "alice", &["branch"])
            .contains("shared")
    );
}

/// As after a push that was killed once the server had made the branch.
#[test]
fn a_branch_the_server_made_already_is_up_to_date_only_at_the_same_commit() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["branch", "made"]);
    env.ok(&ws, "alice", &["branch", "other"]);
    server_branch(&env, "made");
    env.seed("alice", "Source/a.cpp", "newer", Some(1));
    server_branch(&env, "other");

    let out = env.ok(&ws, "alice", &["push", "origin", "made"]);
    assert_eq!(out, "Everything up-to-date\n");
    let fetched = env.ok(&ws, "alice", &["branch", "-r"]);
    assert!(fetched.contains("origin/made"), "{fetched}");
    let refused = env.fails(&ws, "alice", &["push", "origin", "other"]);
    assert!(refused.contains("branch_exists"), "{refused}");
}

/// What the store keeps of a deleted branch is no branch that leads to its commits.
#[test]
fn leaving_a_commit_of_a_branch_deleted_from_here_warns_that_nothing_leads_to_it() {
    let (env, ws) = seeded();
    env.server_branch(&ws, "alice", "feature");
    commit(&env, &ws, "Source/a.cpp", "pushed", "pushed");
    env.ok(&ws, "alice", &["push"]);
    delete_feature(&env, &ws, true);
    env.ok(&ws, "alice", &["switch", "--detach"]);
    env.ok(&ws, "alice", &["branch", "-D", "feature"]);

    let left = env.run(&ws, "alice", &["switch", "main"]);
    let said = String::from_utf8_lossy(&left.stderr);
    assert!(said.contains("leaving 1 commit(s) behind"), "{said}");
}

/// Deletes the server's `feature` from the workspace `ws`, or from another one.
fn delete_feature(env: &Env, ws: &Path, from_here: bool) {
    let args: &[&str] = match from_here {
        true => &["push", "origin", "--delete", "feature"],
        false => &["branch", "-D", "feature"],
    };
    let seed = env.dir("seed");
    let from: &Path = if from_here { ws } else { &seed };
    env.ok(from, "alice", args);
}

/// The head of the server's `feature`.
fn head_of_feature(env: &Env) -> String {
    let listed = env.ok(&env.dir("seed"), "alice", &["branch", "--json"]);
    let listed: serde_json::Value = serde_json::from_str(&listed).unwrap();
    let mut branches = listed["branches"].as_array().unwrap().iter();
    let feature = branches.find(|b| b["name"] == "feature").unwrap();
    feature["head"].as_str().unwrap().to_string()
}

/// The id of the commit that `rev` names in `ws`.
fn commit_at(ws: &Path, rev: &str) -> String {
    git(ws, &["rev-parse", rev]).trim().to_string()
}

#[test]
fn a_deleted_branch_is_published_again_by_push() {
    for from_here in [true, false] {
        for (pushed, unpushed) in [(false, false), (false, true), (true, false), (true, true)] {
            let (env, ws) = seeded();
            env.server_branch(&ws, "alice", "feature");
            if pushed {
                commit(&env, &ws, "Source/a.cpp", "pushed", "pushed");
                env.ok(&ws, "alice", &["push"]);
            }
            delete_feature(&env, &ws, from_here);
            if unpushed {
                commit(&env, &ws, "Source/b.cpp", "mine", "mine");
            }

            let state = format!("here: {from_here}, {pushed}, {unpushed}");
            let said = env.ok(&ws, "alice", &["push"]);
            let made = " * [new branch]      feature -> feature";
            assert!(said.contains(made), "{state}: {said}");
            let tip = env.ok(&ws, "alice", &["log", "--format=%H", "-n", "1"]);
            assert_eq!(head_of_feature(&env), tip.trim(), "{state}");
            let again = env.ok(&ws, "alice", &["push"]);
            assert_eq!(again, "Everything up-to-date\n", "{state}");
        }
    }
}

/// Two commits to `path` on the server's `feature`, made in `ws` or fetched there from another clone.
fn two_commits_on_feature(env: &Env, ws: &Path, path: &str, elsewhere: bool) {
    env.server_branch(ws, "alice", "feature");
    let other = elsewhere.then(|| cloned(env, "other"));
    let by = other.as_deref().unwrap_or(ws);
    if elsewhere {
        env.ok(by, "alice", &["switch", "feature"]);
    }
    commit(env, by, path, "first", "first");
    commit(env, by, path, "second", "second");
    env.ok(by, "alice", &["push"]);
    if elsewhere {
        env.ok(ws, "alice", &["pull"]);
    }
}

/// Deletes the server's `feature` elsewhere and makes it there again, without the commits it had.
fn make_feature_again(env: &Env, ws: &Path) {
    delete_feature(env, ws, false);
    server_branch(env, "feature");
}

#[test]
fn a_branch_made_again_at_an_older_commit_is_moved_forward_by_push() {
    for elsewhere in [false, true] {
        for fetched in [false, true] {
            for more in [false, true] {
                let state = format!("elsewhere: {elsewhere}, {fetched}, {more}");
                let (env, ws) = seeded();
                two_commits_on_feature(&env, &ws, "Source/a.cpp", elsewhere);
                make_feature_again(&env, &ws);
                if fetched {
                    env.ok(&ws, "alice", &["fetch"]);
                }
                if more {
                    commit(&env, &ws, "Source/b.cpp", "mine", "mine");
                }

                let said = env.ok(&ws, "alice", &["push"]);
                assert!(said.contains("feature -> feature"), "{state}: {said}");
                assert!(!said.contains("[new branch]"), "{state}: {said}");
                let tip = git(&ws, &["rev-parse", "feature"]);
                assert_eq!(head_of_feature(&env), tip.trim(), "{state}");
                assert_eq!(git(&ws, &["rev-parse", "origin/feature"]), tip, "{state}");
                let again = env.ok(&ws, "alice", &["push"]);
                assert_eq!(again, "Everything up-to-date\n", "{state}");
            }
        }
    }
}

/// Neither commit holds the other: only a merge of the new one can be pushed.
#[test]
fn a_branch_made_again_on_another_line_takes_a_merge_of_it() {
    let (env, ws) = seeded();
    two_commits_on_feature(&env, &ws, "Source/a.cpp", false);
    env.seed("alice", "Source/b.cpp", "newer", Some(1));
    env.ok(&ws, "alice", &["fetch"]);
    make_feature_again(&env, &ws);
    let refused = env.fails(&ws, "alice", &["push"]);
    assert!(refused.contains("non-fast-forward"), "{refused}");

    env.ok(&ws, "alice", &["merge", "origin/main"]);
    env.ok(&ws, "alice", &["push"]);
    let tip = git(&ws, &["rev-parse", "feature"]);
    assert_eq!(head_of_feature(&env), tip.trim());
}

/// With nothing to send, only the server's own tip is up to date.
#[test]
fn a_push_from_behind_the_servers_branch_is_refused() {
    for made_again in [false, true] {
        for fetched in [false, true] {
            let state = format!("made again: {made_again}, fetched: {fetched}");
            let (env, ws) = seeded();
            two_commits_on_feature(&env, &ws, "Source/a.cpp", false);
            if made_again {
                env.seed("alice", "Source/b.cpp", "newer", Some(1));
                make_feature_again(&env, &ws);
            } else {
                let other = cloned(&env, "other");
                env.ok(&other, "alice", &["switch", "feature"]);
                commit(&env, &other, "Source/b.cpp", "newer", "third");
                env.ok(&other, "alice", &["push"]);
            }
            if fetched {
                env.ok(&ws, "alice", &["fetch"]);
            }

            let there = head_of_feature(&env);
            let known = commit_at(&ws, "origin/feature");
            let refused = env.fails(&ws, "alice", &["push"]);
            assert!(refused.contains("non-fast-forward"), "{state}: {refused}");
            assert!(refused.contains("pyn pull"), "{state}: {refused}");
            assert_eq!(head_of_feature(&env), there, "{state}");
            assert_eq!(commit_at(&ws, "origin/feature"), known, "{state}");

            env.ok(&ws, "alice", &["pull"]);
            env.ok(&ws, "alice", &["push"]);
            let tip = commit_at(&ws, "feature");
            assert_eq!(head_of_feature(&env), tip, "{state}");
            assert_eq!(read(&ws, "Source/a.cpp"), "second", "{state}");
            assert_eq!(read(&ws, "Source/b.cpp"), "newer", "{state}");
        }
    }
}

/// The server has the commits already, so what they add is no new file for the push.
#[test]
fn a_branch_made_again_needs_the_lock_of_an_exclusive_file_its_commits_change() {
    let files = ["Content/new.umap", "Content/old.umap"];
    for (path, merged) in files.iter().flat_map(|p| [(*p, false), (*p, true)]) {
        let env = start();
        env.seed("alice", "Source/a.cpp", "one", None);
        env.seed("alice", "Content/old.umap", "zero", None);
        let ws = cloned(&env, "ws");
        if ws.join(path).exists() {
            env.ok(&ws, "alice", &["lock", path]);
        }
        two_commits_on_feature(&env, &ws, path, false);
        let second = commit_at(&ws, "feature");
        make_feature_again(&env, &ws);

        let refused = env.fails(&ws, "alice", &["push"]);
        assert!(refused.contains("Run `pyn fetch` first"), "{refused}");
        assert!(refused.contains("pyn lock"), "{refused}");
        assert!(refused.contains(path), "{refused}");
        assert_eq!(commit_at(&ws, "origin/feature"), second, "{path}");
        // Either way that the refusal names.
        env.ok(&ws, "alice", &["fetch"]);
        if merged {
            let reset = "run `pyn fetch`, then `pyn reset --hard origin/feature`";
            assert!(refused.contains(reset), "{refused}");
            env.ok(
                &ws,
                "alice",
                &["reset", "--hard", "--yes", "origin/feature"],
            );
            env.ok(&ws, "alice", &["merge", &second[..10]]);
        } else {
            env.ok(&ws, "alice", &["lock", path]);
        }
        env.ok(&ws, "alice", &["push"]);
        let tip = git(&ws, &["rev-parse", "feature"]);
        assert_eq!(head_of_feature(&env), tip.trim(), "{path}");
    }
}

#[test]
fn a_branch_is_pushed_without_the_commits_it_had_before_it_was_deleted() {
    for (made_again, fetched) in [(false, false), (true, false), (true, true)] {
        let state = format!("made again: {made_again}, {fetched}");
        let (env, ws) = seeded();
        two_commits_on_feature(&env, &ws, "Source/a.cpp", false);
        env.ok(&ws, "alice", &["branch", "older", "HEAD~1"]);
        match made_again {
            true => make_feature_again(&env, &ws),
            false => delete_feature(&env, &ws, false),
        }
        if fetched {
            env.ok(&ws, "alice", &["fetch"]);
        }

        let push = ["push", "origin", "older:feature"];
        env.ok(&ws, "alice", &push);
        let older = git(&ws, &["rev-parse", "older"]);
        assert_eq!(head_of_feature(&env), older.trim(), "{state}");

        // The server still has the commit that was left out.
        env.ok(&ws, "alice", &["switch", "older"]);
        commit(&env, &ws, "Source/b.cpp", "mine", "mine");
        env.ok(&ws, "alice", &["merge", "feature"]);
        env.ok(&ws, "alice", &push);
        let older = git(&ws, &["rev-parse", "older"]);
        assert_eq!(head_of_feature(&env), older.trim(), "{state}");
        assert_eq!(read(&ws, "Source/a.cpp"), "second", "{state}");
    }
}

#[test]
fn commits_are_replayed_on_a_branch_deleted_from_this_workspace() {
    for (replay, of) in [
        ("rebase", "topic"),
        ("cherry-pick", "topic"),
        ("revert", "HEAD~1"),
    ] {
        let (env, ws) = seeded();
        env.ok(&ws, "alice", &["switch", "-c", "topic"]);
        commit(&env, &ws, "Source/c.cpp", "topic", "topic");
        env.ok(&ws, "alice", &["switch", "main"]);
        env.server_branch(&ws, "alice", "feature");
        commit(&env, &ws, "Source/a.cpp", "mine", "mine");
        commit(&env, &ws, "Source/b.cpp", "mine", "mine too");
        delete_feature(&env, &ws, true);
        env.ok(&ws, "alice", &["fetch"]);

        env.ok(&ws, "alice", &[replay, of]);
        assert_eq!(read(&ws, "Source/b.cpp"), "mine", "{replay}");
        if replay == "revert" {
            assert_eq!(read(&ws, "Source/a.cpp"), "one");
        } else {
            assert_eq!(read(&ws, "Source/c.cpp"), "topic", "{replay}");
        }
        env.ok(&ws, "alice", &["push"]);
    }
}

#[test]
fn a_pull_on_a_deleted_branch_leaves_it_as_it_is() {
    for from_here in [true, false] {
        let (env, ws) = seeded();
        env.server_branch(&ws, "alice", "feature");
        delete_feature(&env, &ws, from_here);
        commit(&env, &ws, "Source/b.cpp", "mine", "mine");
        env.seed("alice", "Source/a.cpp", "newer", Some(1));

        let pulled = env.ok(&ws, "alice", &["pull"]);
        // The fetch in it brings `main`.
        assert!(pulled.ends_with("Already up to date.\n"), "{pulled}");
        assert_eq!(read(&ws, "Source/a.cpp"), "one", "here: {from_here}");
        env.ok(&ws, "alice", &["push"]);
    }
}

/// The other repository has nothing of a branch that was pushed to the first one and deleted there again.
#[test]
fn a_branch_deleted_in_one_repository_is_published_whole_in_another() {
    const COPY: &str = "alice/copy";
    for (more, merged) in [(false, false), (true, false), (false, true)] {
        let state = format!("{more}, {merged}");
        let (env, ws) = seeded();
        let allow = ["repo", "edit", REPO, "--allow-private-forks", "true"];
        env.ok(&ws, "alice", &allow);
        env.ok(&ws, "alice", &["repo", "fork", REPO, "--name", "copy"]);
        let in_copy = |args: &[&str]| {
            let out = env.run_with_vars(&ws, "alice", args, "UTC", &[("PYN_REPO", COPY)]);
            let said = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{state}: {args:?}: {said}");
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        env.ok(&ws, "alice", &["switch", "-c", "feature"]);
        commit(&env, &ws, "Source/a.cpp", "first", "first");
        commit(&env, &ws, "Source/b.cpp", "second", "second");
        env.ok(&ws, "alice", &["push", "origin", "feature"]);
        env.ok(&ws, "alice", &["push", "origin", "--delete", "feature"]);

        in_copy(&["config", "set", "repo", COPY]);
        if more {
            std::fs::write(ws.join("Source/a.cpp"), "third").unwrap();
            in_copy(&["commit", "-a", "-m", "third"]);
        }
        let pushed = if merged { "main" } else { "feature" };
        if merged {
            in_copy(&["switch", "main"]);
            in_copy(&["merge", "--no-ff", "feature", "-m", "merged"]);
        }
        in_copy(&["push", "origin", pushed]);
        let tip = in_copy(&["log", "--format=%H", "-n", "1"]);
        let listed: serde_json::Value = serde_json::from_str(&env.ok(
            &env.dir("seed"),
            "alice",
            &["--repo", COPY, "branch", "--json"],
        ))
        .unwrap();
        let mut branches = listed["branches"].as_array().unwrap().iter();
        let there = branches.find(|b| b["name"] == pushed).unwrap();
        assert_eq!(there["head"], tip.trim(), "{state}");
    }
}

/// What was deleted from a repository says nothing about one made later under its name.
#[test]
fn a_branch_is_published_whole_in_a_repository_made_again_under_the_same_name() {
    const COPY: &str = "alice/copy";
    for more in [false, true] {
        let (env, ws) = seeded();
        let allow = ["repo", "edit", REPO, "--allow-private-forks", "true"];
        env.ok(&ws, "alice", &allow);
        let fork = ["repo", "fork", REPO, "--name", "copy"];
        env.ok(&ws, "alice", &fork);
        let in_copy = |args: &[&str]| {
            let out = env.run_with_vars(&ws, "alice", args, "UTC", &[("PYN_REPO", COPY)]);
            let said = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{more}: {args:?}: {said}");
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        in_copy(&["config", "set", "repo", COPY]);
        in_copy(&["switch", "-c", "feature"]);
        commit(&env, &ws, "Source/a.cpp", "first", "first");
        in_copy(&["push", "origin", "feature"]);
        in_copy(&["push", "origin", "--delete", "feature"]);
        env.ok(&ws, "alice", &["repo", "delete", COPY, "--yes"]);
        env.ok(&ws, "alice", &fork);

        if more {
            std::fs::write(ws.join("Source/a.cpp"), "second").unwrap();
            in_copy(&["commit", "-a", "-m", "second"]);
        }
        in_copy(&["push", "origin", "feature"]);
        let tip = in_copy(&["log", "--format=%H", "-n", "1"]);
        let args = ["--repo", COPY, "branch", "--json"];
        let listed: serde_json::Value =
            serde_json::from_str(&env.ok(&env.dir("seed"), "alice", &args)).unwrap();
        let mut branches = listed["branches"].as_array().unwrap().iter();
        let there = branches.find(|b| b["name"] == "feature").unwrap();
        assert_eq!(there["head"], tip.trim(), "{more}");
    }
}

/// The repository had the merged commit before it was made again under its name, and does not have it now.
#[test]
fn a_merge_of_a_commit_from_before_a_repository_was_made_again_is_pushed_with_it() {
    const COPY: &str = "alice/copy";
    for merged_before in [false, true] {
        let (env, ws) = seeded();
        let allow = ["repo", "edit", REPO, "--allow-private-forks", "true"];
        env.ok(&ws, "alice", &allow);
        let fork = ["repo", "fork", REPO, "--name", "copy"];
        env.ok(&ws, "alice", &fork);
        let in_copy = |args: &[&str]| {
            let out = env.run_with_vars(&ws, "alice", args, "UTC", &[("PYN_REPO", COPY)]);
            let said = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{merged_before}: {args:?}: {said}");
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let merge = || {
            in_copy(&["switch", "main"]);
            std::fs::write(ws.join("Source/b.cpp"), "mine").unwrap();
            in_copy(&["commit", "-a", "-m", "mine"]);
            in_copy(&["merge", "feature"]);
        };
        in_copy(&["config", "set", "repo", COPY]);
        in_copy(&["switch", "-c", "feature"]);
        commit(&env, &ws, "Source/a.cpp", "first", "first");
        in_copy(&["push", "origin", "feature"]);
        if merged_before {
            in_copy(&["push", "origin", "--delete", "feature"]);
            merge();
        }
        env.ok(&ws, "alice", &["repo", "delete", COPY, "--yes"]);
        env.ok(&ws, "alice", &fork);
        let seed = env.dir("seed");
        if !merged_before {
            env.ok(&seed, "alice", &["--repo", COPY, "branch", "feature"]);
            in_copy(&["fetch"]);
            merge();
        }

        in_copy(&["push", "origin", "main"]);
        let tip = in_copy(&["log", "--format=%H", "-n", "1"]);
        let args = ["--repo", COPY, "log", "--format=%H", "-n", "1"];
        let there = env.ok(&seed, "alice", &args);
        assert_eq!(there, tip, "{merged_before}");
    }
}

#[test]
fn a_push_with_nothing_to_send_asks_the_server_once() {
    let (env, ws) = seeded();
    env.take_requests();
    assert_eq!(env.ok(&ws, "alice", &["push"]), "Everything up-to-date\n");
    let asked = env.take_requests();
    assert_eq!(asked, [format!("GET /v1/repos/{REPO}/branches/main")]);
}

#[test]
fn a_workspace_without_a_store_deletes_server_branches_through_push() {
    let (env, _) = seeded();
    let plain = env.dir("plain2");
    env.ok(
        &env.dir("home"),
        "alice",
        &[
            "clone",
            "--no-local-store",
            &env.source(REPO),
            plain.to_str().unwrap(),
        ],
    );
    env.ok(&plain, "alice", &["branch", "one"]);
    env.ok(&plain, "alice", &["branch", "two"]);
    let out = env.ok(&plain, "alice", &["push", "--delete", "one"]);
    assert!(out.contains(" - [deleted]         one"), "{out}");
    env.ok(&plain, "alice", &["push", "origin", ":two"]);
    assert_eq!(env.ok(&plain, "alice", &["branch"]), "* main\n");
}

#[test]
fn a_commit_checks_out_with_a_detached_head_and_commits_there_belong_to_no_branch() {
    let (env, ws) = seeded();
    commit(&env, &ws, "Source/a.cpp", "two", "second");
    let first = git(&ws, &["rev-parse", "main~1"]).trim().to_string();
    let main = git(&ws, &["rev-parse", "main"]);

    env.ok(&ws, "alice", &["checkout", &first]);
    assert_eq!(read(&ws, "Source/a.cpp"), "one");
    let status = env.ok(&ws, "alice", &["status"]);
    assert!(
        status.contains(&format!("HEAD detached at {}", &first[..10])),
        "{status}"
    );
    let listed = env.ok(&ws, "alice", &["branch"]);
    assert!(
        listed.contains(&format!("* (HEAD detached at {})", &first[..10])),
        "{listed}"
    );
    assert!(listed.contains("  main"), "{listed}");
    assert_eq!(env.ok(&ws, "alice", &["branch", "--show-current"]), "");
    let err = env.fails(&ws, "alice", &["branch", "HEAD"]);
    assert!(err.contains("not a valid branch name"), "{err}");

    commit(&env, &ws, "Source/b.cpp", "detached work", "on nothing");
    assert_eq!(git(&ws, &["rev-parse", "main"]), main);
    let err = env.fails(&ws, "alice", &["push"]);
    assert!(err.contains("not currently on a branch"), "{err}");

    let out = env.run(&ws, "alice", &["switch", "main"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(err.contains("leaving 1 commit(s) behind"), "{err}");
    assert_eq!(read(&ws, "Source/a.cpp"), "two");
    assert_eq!(read(&ws, "Source/b.cpp"), "bee");
    assert_eq!(env.ok(&ws, "alice", &["branch"]), "* main\n");
}

#[test]
fn switch_detach_takes_a_commit_or_stays_and_a_branch_made_there_keeps_the_work() {
    let (env, ws) = seeded();
    commit(&env, &ws, "Source/a.cpp", "two", "second");

    env.ok(&ws, "alice", &["switch", "--detach"]);
    assert!(
        env.ok(&ws, "alice", &["status"])
            .contains("HEAD detached at")
    );
    env.ok(&ws, "alice", &["switch", "--detach", "HEAD~1"]);
    assert_eq!(read(&ws, "Source/a.cpp"), "one");
    let err = env.fails(&ws, "alice", &["switch", "--detach", "-c", "x"]);
    assert!(err.contains("not both"), "{err}");
    let err = env.fails(&ws, "alice", &["switch", "nowhere"]);
    assert!(err.contains("invalid reference"), "{err}");

    commit(&env, &ws, "Source/b.cpp", "kept", "kept work");
    env.ok(&ws, "alice", &["switch", "-c", "saved"]);
    assert_eq!(env.ok(&ws, "alice", &["branch"]), "  main\n* saved\n");
    assert_eq!(read(&ws, "Source/b.cpp"), "kept");
    env.ok(&ws, "alice", &["switch", "main"]);
    assert_eq!(read(&ws, "Source/b.cpp"), "bee");
}

#[test]
fn switch_dash_returns_to_the_previous_branch() {
    let (env, ws) = seeded();
    let err = env.fails(&ws, "alice", &["switch", "-"]);
    assert!(err.contains("no previous branch"), "{err}");
    env.ok(&ws, "alice", &["switch", "-c", "other"]);
    env.ok(&ws, "alice", &["switch", "-"]);
    assert_eq!(
        env.ok(&ws, "alice", &["branch", "--show-current"]),
        "main\n"
    );
    env.ok(&ws, "alice", &["switch", "-"]);
    assert_eq!(
        env.ok(&ws, "alice", &["branch", "--show-current"]),
        "other\n"
    );
}

#[test]
fn a_forced_rename_replaces_an_existing_branch_but_not_the_current_one() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["branch", "old"]);
    env.ok(&ws, "alice", &["branch", "taken"]);
    let err = env.fails(&ws, "alice", &["branch", "-m", "old", "taken"]);
    assert!(err.contains("already exists"), "{err}");
    env.ok(&ws, "alice", &["branch", "-M", "old", "taken"]);
    assert_eq!(env.ok(&ws, "alice", &["branch"]), "* main\n  taken\n");
    let err = env.fails(&ws, "alice", &["branch", "-M", "taken", "main"]);
    assert!(err.contains("this workspace is on"), "{err}");
    let err = env.fails(&ws, "alice", &["branch", "-M", "missing", "taken"]);
    assert!(err.contains("no branch named"), "{err}");
    assert_eq!(env.ok(&ws, "alice", &["branch"]), "* main\n  taken\n");
}

fn json(out: &str) -> serde_json::Value {
    serde_json::from_str(out.trim()).unwrap()
}

#[test]
fn a_detached_head_names_its_commit_in_json_and_logs_only_its_own_history() {
    let (env, ws) = seeded();
    let first = git(&ws, &["rev-parse", "main~1"]).trim().to_string();
    let newer = git(&ws, &["rev-parse", "main"]).trim().to_string();

    let on_branch = json(&env.ok(&ws, "alice", &["status", "--json"]));
    assert_eq!(on_branch["detached"], false);
    assert_eq!(on_branch["head"], newer.as_str());

    env.ok(&ws, "alice", &["checkout", "--detach", &first]);
    let status = json(&env.ok(&ws, "alice", &["status", "--json"]));
    assert_eq!(status["branch"], serde_json::Value::Null);
    assert_eq!(
        (status["head"].as_str(), status["detached"].as_bool()),
        (Some(first.as_str()), Some(true))
    );
    let branches = json(&env.ok(&ws, "alice", &["branch", "--json"]));
    assert_eq!(branches["current"], serde_json::Value::Null);
    assert_eq!(
        (branches["head"].as_str(), branches["detached"].as_bool()),
        (Some(first.as_str()), Some(true))
    );

    let ids = |doc: &serde_json::Value| -> Vec<String> {
        doc["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["commit"].as_str().unwrap().to_string())
            .collect()
    };
    let log = json(&env.ok(&ws, "alice", &["log", "--json"]));
    assert_eq!(ids(&log), vec![first.clone()]);
    assert_eq!(log["entries"][0]["published"], true);
    let human = env.ok(&ws, "alice", &["log", "--commits"]);
    assert!(
        human.contains(&first[..10]) && !human.contains(&newer[..10]),
        "{human}"
    );

    commit(&env, &ws, "Source/a.cpp", "two", "on nothing");
    let work = git(&ws, &["rev-parse", "HEAD"]).trim().to_string();
    assert_eq!(
        json(&env.ok(&ws, "alice", &["status", "--json"]))["head"],
        work.as_str()
    );
    let log = json(&env.ok(&ws, "alice", &["log", "--json"]));
    assert_eq!(ids(&log), [work.clone(), first.clone()]);
    assert_eq!(
        (
            log["entries"][0]["published"].clone(),
            log["entries"][1]["published"].clone()
        ),
        (false.into(), true.into())
    );
    let human = env.ok(&ws, "alice", &["log", "--commits"]);
    assert!(
        human.contains(&work[..10]) && !human.contains(&newer[..10]),
        "{human}"
    );
    let formatted = env.ok(&ws, "alice", &["log", "--oneline"]);
    assert!(
        formatted.contains(&first[..7]) && !formatted.contains(&newer[..7]),
        "{formatted}"
    );

    let path = json(&env.ok(&ws, "alice", &["log", "--json", "Source/a.cpp"]));
    assert_eq!(ids(&path), [work, first]);
    let table = env.ok(&ws, "alice", &["log", "Source/a.cpp"]);
    assert!(!table.contains(&newer[..10]), "{table}");
}

fn branches(env: &Env, ws: &Path) -> Vec<String> {
    let listed = env.ok(ws, "alice", &["branch"]);
    listed.lines().map(str::to_string).collect()
}

/// Whether the disk under `ws` takes two spellings of a name for one file, as on macOS and Windows.
fn folds_case(ws: &Path) -> bool {
    ws.join(".PYN").exists()
}

#[test]
fn a_forced_rename_over_another_spelling_leaves_one_branch_and_one_setting() {
    let (env, ws) = seeded();
    if !folds_case(&ws) {
        return;
    }
    server_branch(&env, "feature");
    env.ok(&ws, "alice", &["fetch"]);
    env.ok(&ws, "alice", &["branch", "work"]);
    env.ok(&ws, "alice", &["branch", "-u", "origin/feature", "work"]);
    env.ok(&ws, "alice", &["branch", "-M", "main", "WORK"]);
    let listed = branches(&env, &ws);
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert!(listed[0].starts_with("* ") && listed[0][2..].eq_ignore_ascii_case("work"));
    let settings = config(&ws);
    let sections = settings
        .lines()
        .filter(|l| l.to_ascii_lowercase().starts_with("[branch "))
        .collect::<Vec<_>>();
    assert_eq!(sections.len(), 1, "{settings}");
    assert!(
        sections[0].to_ascii_lowercase().contains("\"work\""),
        "{settings}"
    );
}

#[test]
fn a_change_of_case_renames_the_branch_and_keeps_its_commits() {
    for flag in ["-m", "-M"] {
        let (env, ws) = seeded();
        commit(&env, &ws, "Source/a.cpp", "two", "second");
        let tip = git(&ws, &["rev-parse", "HEAD"]);
        env.ok(&ws, "alice", &["branch", flag, "Main"]);
        assert_eq!(branches(&env, &ws), ["* Main"], "{flag}");
        assert_eq!(git(&ws, &["rev-parse", "HEAD"]), tip);
        assert_eq!(git(&ws, &["symbolic-ref", "HEAD"]), "refs/heads/Main\n");
        assert!(config(&ws).contains("[branch \"Main\"]"), "{}", config(&ws));
        assert!(
            !config(&ws).contains("[branch \"main\"]"),
            "{}",
            config(&ws)
        );
        commit(&env, &ws, "Source/a.cpp", "three", "third");
        assert_eq!(git(&ws, &["log", "--format=%s", "-2"]), "third\nsecond\n");

        // Another branch than the current one.
        env.ok(&ws, "alice", &["branch", "Topic/One"]);
        env.ok(&ws, "alice", &["branch", flag, "Topic/One", "topic/one"]);
        assert_eq!(branches(&env, &ws), ["* Main", "  topic/one"], "{flag}");
        env.ok(&ws, "alice", &["switch", "topic/one"]);
    }
}

/// Why each entry of a reflog was made, newest first.
fn whys(env: &Env, ws: &Path, name: &str) -> Vec<String> {
    let log = env.ok(ws, "alice", &["reflog", name]);
    log.lines()
        .map(|l| l.split_once("}: ").map_or("", |(_, why)| why).to_string())
        .collect()
}

#[test]
fn a_rename_takes_the_log_along_to_every_kind_of_name() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    commit(&env, &ws, "Source/a.cpp", "two", "second");
    env.ok(&ws, "alice", &["commit", "--amend", "-m", "amended"]);
    let tip = git(&ws, &["rev-parse", "topic"]);
    env.ok(&ws, "alice", &["branch", "dir/only", "main"]);
    // Another spelling, a folder that is not there, a folder of its own name and back, and over another branch.
    let names = ["Topic", "feature/x", "feature/x/y", "feature", "dir/only"];
    let (mut old, mut count) = ("topic", 3);
    for new in names {
        env.ok(&ws, "alice", &["branch", "-M", new]);
        let log = whys(&env, &ws, new);
        let line = format!("Branch: renamed refs/heads/{old} to refs/heads/{new}");
        assert_eq!(log[0], line);
        count += 1;
        assert_eq!(log.len(), count, "{new}: {log:?}");
        assert_eq!(whys(&env, &ws, "HEAD")[0], line);
        assert_eq!(git(&ws, &["rev-parse", "HEAD"]), tip);
        old = new;
    }
    let dropped = git(&ws, &["log", "-g", "--format=%s", "dir/only"]);
    assert!(dropped.contains("second\n"), "{dropped}");
    assert_eq!(branches(&env, &ws), ["* dir/only", "  main"]);
    env.ok(&ws, "alice", &["branch", "-D", "main"]);
    let logs = env.ok(&ws, "alice", &["reflog", "list"]);
    assert_eq!(
        logs.lines().collect::<Vec<_>>(),
        ["HEAD", "refs/heads/dir/only", "refs/remotes/origin/main"]
    );
    let logs = store(&ws).join("logs").join("refs");
    assert!(!logs.join("heads").join("main").exists());
    let staged = std::fs::read_dir(logs.join("renaming"));
    assert_eq!(staged.into_iter().flatten().count(), 0);
}

#[test]
fn another_spelling_never_reaches_the_branch_the_workspace_is_on() {
    let (env, ws) = seeded();
    commit(&env, &ws, "Source/a.cpp", "two", "second");
    let tip = git(&ws, &["rev-parse", "HEAD"]);
    env.ok(&ws, "alice", &["branch", "other"]);
    env.fails(&ws, "alice", &["branch", "-D", "MAIN"]);
    env.fails(&ws, "alice", &["branch", "-M", "MAIN", "x"]);
    env.fails(&ws, "alice", &["branch", "-m", "MAIN", "x"]);
    if folds_case(&ws) {
        env.ok(&ws, "alice", &["switch", "other"]);
        env.ok(&ws, "alice", &["switch", "MAIN"]);
        env.fails(&ws, "alice", &["branch", "-M", "other", "MAIN"]);
        env.fails(&ws, "alice", &["branch", "MAIN"]);
        env.fails(&ws, "alice", &["switch", "-c", "MAIN"]);
    } else {
        env.fails(&ws, "alice", &["switch", "MAIN"]);
        env.ok(&ws, "alice", &["branch", "-M", "other", "MAIN"]);
        env.ok(&ws, "alice", &["branch", "-m", "MAIN", "other"]);
    }
    assert_eq!(branches(&env, &ws), ["* main", "  other"]);
    assert_eq!(git(&ws, &["rev-parse", "HEAD"]), tip);
}

#[test]
fn no_branch_is_called_head_in_any_case() {
    let (env, ws) = seeded();
    server_branch(&env, "head");
    commit(&env, &ws, "Source/a.cpp", "two", "second");
    env.ok(&ws, "alice", &["branch", "topic"]);
    for name in ["head", "Head", "HEAD", "head/x"] {
        for args in [
            &["branch", name][..],
            &["branch", "-m", name],
            &["branch", "-m", "topic", name],
            &["branch", "-M", "topic", name],
            &["switch", "-c", name],
            &["checkout", "-b", name],
        ] {
            let err = env.fails(&ws, "alice", args);
            assert!(err.contains("not a valid branch name"), "{args:?}: {err}");
        }
    }
    env.ok(&ws, "alice", &["fetch"]);
    env.fails(&ws, "alice", &["switch", "head"]);
    assert_eq!(branches(&env, &ws), ["* main", "  topic"]);
    env.ok(
        &ws,
        "alice",
        &["switch", "-c", "upstream-head", "origin/head"],
    );
}

#[test]
fn a_branch_already_called_head_survives_a_detached_checkout() {
    let (env, ws) = seeded();
    commit(&env, &ws, "Source/a.cpp", "two", "second");
    let tip = git(&ws, &["rev-parse", "main"]);
    git(&ws, &["update-ref", "refs/heads/head", "main"]);
    let first = git(&ws, &["rev-parse", "main~1"]).trim().to_string();
    let detached = env.run(&ws, "alice", &["checkout", &first]);
    assert_eq!(detached.status.success(), !folds_case(&ws));
    env.ok(&ws, "alice", &["switch", "main"]);
    assert_eq!(git(&ws, &["rev-parse", "refs/heads/head"]), tip);
    env.ok(&ws, "alice", &["branch", "-m", "head", "kept"]);
    assert_eq!(branches(&env, &ws), ["  kept", "* main"]);
    env.ok(&ws, "alice", &["checkout", &first]);
    env.ok(&ws, "alice", &["switch", "main"]);
    assert_eq!(git(&ws, &["rev-parse", "kept"]), tip);
}

#[test]
fn a_rename_never_touches_a_branch_that_was_not_named() {
    let (env, ws) = seeded();
    for name in ["side", "side.renaming", "renaming"] {
        env.ok(&ws, "alice", &["switch", "-c", name]);
        commit(&env, &ws, "Source/a.cpp", name, name);
    }
    let tip = git(&ws, &["rev-parse", "side.renaming"]);
    env.ok(&ws, "alice", &["branch", "-m", "side", "Side"]);
    assert_eq!(
        branches(&env, &ws),
        ["  Side", "  main", "* renaming", "  side.renaming"]
    );
    assert_eq!(git(&ws, &["rev-parse", "side.renaming"]), tip);
    assert_eq!(git(&ws, &["for-each-ref", "refs/renaming"]), "");
}

#[test]
fn a_rename_that_fails_leaves_the_branch_and_what_it_follows() {
    let (env, ws) = seeded();
    server_branch(&env, "a/b");
    env.ok(&ws, "alice", &["switch", "a/b"]);
    commit(&env, &ws, "Source/a.cpp", "work", "work");
    let tip = git(&ws, &["rev-parse", "a/b"]);
    // A branch that stands where the new name needs a folder.
    if !folds_case(&ws) {
        env.ok(&ws, "alice", &["branch", "A", "main"]);
        for flag in ["-m", "-M"] {
            env.fails(&ws, "alice", &["branch", flag, "a/b", "A/b"]);
            assert_eq!(branches(&env, &ws), ["  A", "* a/b", "  main"]);
        }
    }
    env.fails(&ws, "alice", &["branch", "-m", "a/b", "A/b.lock"]);
    assert_eq!(git(&ws, &["rev-parse", "a/b"]), tip);
    assert!(config(&ws).contains("[branch \"a/b\"]"), "{}", config(&ws));
    assert_eq!(git(&ws, &["for-each-ref", "refs/renaming"]), "");
    commit(&env, &ws, "Source/a.cpp", "more", "more");
    assert_eq!(git(&ws, &["log", "--format=%s", "-2"]), "more\nwork\n");
}

#[test]
fn a_rename_cut_off_half_way_keeps_the_branch() {
    let (env, ws) = seeded();
    commit(&env, &ws, "Source/a.cpp", "work", "work");
    let tip = git(&ws, &["rev-parse", "main"]).trim().to_string();
    git(&ws, &["update-ref", "refs/renaming/main", &tip]);
    if !folds_case(&ws) {
        // Another branch that differs only in case is not the one being renamed.
        git(&ws, &["update-ref", "refs/heads/MAIN", "main~1"]);
    }
    git(&ws, &["update-ref", "-d", "refs/heads/main"]);
    commit(&env, &ws, "Source/a.cpp", "more", "more");
    assert_eq!(
        git(&ws, &["log", "--format=%s", "-2", "main"]),
        "more\nwork\n"
    );
    assert_eq!(git(&ws, &["for-each-ref", "refs/renaming"]), "");
}

#[test]
fn branches_whose_folders_differ_in_case_can_be_switched_to_again() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["branch", "Feature/x"]);
    server_branch(&env, "feature/y");
    env.ok(&ws, "alice", &["switch", "feature/y"]);
    let listed = if folds_case(&ws) {
        "Feature/y"
    } else {
        "feature/y"
    };
    let here = || env.ok(&ws, "alice", &["branch", "--show-current"]);
    assert_eq!(here(), format!("{listed}\n"));
    commit(&env, &ws, "Source/a.cpp", "why", "why");
    env.ok(&ws, "alice", &["push"]);
    env.ok(&ws, "alice", &["switch", "Feature/x"]);
    for name in ["feature/y", listed] {
        env.ok(&ws, "alice", &["switch", name]);
        assert_eq!(here(), format!("{listed}\n"), "{name}");
        assert_eq!(read(&ws, "Source/a.cpp"), "why");
        env.ok(&ws, "alice", &["checkout", "main"]);
    }
    assert!(config(&ws).contains(&format!("[branch \"{listed}\"]")));
    env.ok(&ws, "alice", &["switch", "-c", "feature/z"]);
    let now = here();
    assert!(branches(&env, &ws).contains(&format!("* {}", now.trim())));
    env.ok(&ws, "alice", &["branch", "-m", "Feature/w"]);
    let now = here();
    assert!(branches(&env, &ws).contains(&format!("* {}", now.trim())));
}

#[test]
fn a_forced_rename_that_is_refused_leaves_the_branch_it_would_replace() {
    let (env, ws) = seeded();
    env.ok(&ws, "alice", &["branch", "topic"]);
    commit(&env, &ws, "Source/a.cpp", "two", "second");
    let tip = git(&ws, &["rev-parse", "main"]);
    git(&ws, &["update-ref", "refs/heads/head", "main"]);
    let err = env.fails(&ws, "alice", &["branch", "-M", "topic", "head"]);
    assert!(err.contains("not a valid branch name"), "{err}");
    assert_eq!(git(&ws, &["rev-parse", "refs/heads/head"]), tip);
    env.ok(&ws, "alice", &["branch", "-m", "head", "kept"]);
    env.fails(&ws, "alice", &["branch", "-M", "nosuch", "kept"]);
    assert_eq!(git(&ws, &["rev-parse", "kept"]), tip);

    // Writing the name fails: a lock that another command left.
    let lock = store(&ws).join("refs").join("heads").join("kept.lock");
    std::fs::write(&lock, "").unwrap();
    env.fails(&ws, "alice", &["branch", "-M", "topic", "kept"]);
    std::fs::remove_file(&lock).unwrap();
    assert_eq!(git(&ws, &["rev-parse", "kept"]), tip);
    // It fails later, with the name already written: the settings cannot be.
    let lock = store(&ws).join("config.lock");
    std::fs::write(&lock, "").unwrap();
    env.fails(&ws, "alice", &["branch", "-M", "topic", "kept"]);
    env.fails(&ws, "alice", &["branch", "-m", "main", "trunk"]);
    std::fs::remove_file(&lock).unwrap();
    assert_eq!(
        git(&ws, &["rev-parse", "kept", "main"]),
        format!("{tip}{tip}")
    );
    assert_eq!(branches(&env, &ws), ["  kept", "* main", "  topic"]);
}

/// The store as a killed rename of `main` leaves it: the commit only under the helper ref.
fn cut_off(ws: &Path) -> String {
    let tip = git(ws, &["rev-parse", "main"]).trim().to_string();
    git(ws, &["update-ref", "refs/renaming/main", &tip]);
    git(ws, &["update-ref", "-d", "refs/heads/main"]);
    tip
}

#[test]
fn a_killed_rename_is_read_through_and_repaired_by_the_next_change() {
    let (env, ws) = seeded();
    commit(&env, &ws, "Source/a.cpp", "work", "work");
    let tip = cut_off(&ws);
    assert!(env.ok(&ws, "alice", &["log", "--commits"]).contains("work"));
    let status = env.ok(&ws, "alice", &["--json", "status"]);
    assert_eq!(json(&status)["head"], tip.as_str());
    env.ok(&ws, "alice", &["diff"]);
    assert_eq!(git(&ws, &["for-each-ref", "refs/heads"]), "", "only read");
    assert_eq!(branches(&env, &ws), ["* main"]);
    commit(&env, &ws, "Source/a.cpp", "more", "more");
    assert_eq!(
        git(&ws, &["log", "--format=%s", "-2", "main"]),
        "more\nwork\n"
    );
    assert_eq!(git(&ws, &["for-each-ref", "refs/renaming"]), "");

    // What cannot be repaired is said, and nothing new is started.
    let tip = cut_off(&ws);
    let lock = store(&ws).join("refs").join("heads").join("main.lock");
    std::fs::write(&lock, "").unwrap();
    std::fs::write(ws.join("Source/a.cpp"), "again").unwrap();
    let err = env.fails(&ws, "alice", &["commit", "-am", "again"]);
    assert!(err.contains("rename was interrupted"), "{err}");
    std::fs::remove_file(&lock).unwrap();
    env.ok(&ws, "alice", &["commit", "-am", "again"]);
    assert_eq!(git(&ws, &["rev-parse", "main~1"]).trim(), tip);
}

#[test]
fn a_rename_that_is_still_running_is_waited_for() {
    let (env, ws) = seeded();
    let tip = cut_off(&ws);
    let lock = std::fs::File::create(store(&ws).join("renaming.lock")).unwrap();
    lock.lock().unwrap();
    let mut other = env.spawn(&ws, "alice", &["branch", "topic"]);
    assert!(
        env.ok(&ws, "alice", &["log", "--commits"])
            .contains(&tip[..10])
    );
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(other.try_wait().unwrap().is_none(), "it waits");
    assert_eq!(git(&ws, &["for-each-ref", "refs/heads"]), "");
    git(&ws, &["update-ref", "refs/heads/main", &tip]);
    git(&ws, &["update-ref", "-d", "refs/renaming/main"]);
    drop(lock);
    assert!(other.wait().unwrap().success());
    assert_eq!(branches(&env, &ws), ["* main", "  topic"]);
}
