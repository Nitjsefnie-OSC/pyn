//! A local-store workspace whose exclusive copy was edited on an older revision than the commit it would land on:
//! every commit form refuses it before writing anything, and push refuses a local commit that already holds one
//! (issue #1692).

use crate::common;

use std::path::{Path, PathBuf};
use std::process::Command;

use common::{Env, REPO, start};

const MAP: &str = "Content/m.umap";
const NOTES: &str = "Source/a.cpp";

/// Alice's local-store workspace holds revision 1 of the map with her edit on it; bob has published revision 2 and
/// `pyn update` has moved her local branch to it, leaving the edited copy behind.
fn edited_behind() -> (Env, PathBuf) {
    let env = start();
    env.seed("alice", MAP, "map one", None);
    env.seed("alice", NOTES, "notes one", None);
    let ws = env.dir("ws");
    env.ok(
        &env.dir("home"),
        "alice",
        &[
            "clone",
            "--local-store",
            &env.source(REPO),
            ws.to_str().unwrap(),
        ],
    );
    let ws = pyn_git::canonicalize(&ws).unwrap();
    env.seed("bob", MAP, "map two", Some(1));
    env.ok(&ws, "alice", &["edit", MAP]);
    std::fs::write(ws.join(MAP), "map mine").unwrap();
    let out = env.ok(&ws, "alice", &["update"]);
    assert!(out.contains(&format!("skipped {MAP}")), "{out}");
    (env, ws)
}

/// What a commit made on revision `base` of the map would have recorded, whatever the commit did.
fn set_recorded_base(ws: &Path, base: u64) {
    let file = ws.join(".pyn/local_only/state/edit_bases.toml");
    let text = std::fs::read_to_string(&file).unwrap();
    let text: Vec<String> = text
        .lines()
        .map(|l| match l.split_once(" = ") {
            Some((blob, _)) if !l.starts_with('[') => format!("{blob} = {base}"),
            _ => l.to_string(),
        })
        .collect();
    std::fs::write(&file, text.join("\n")).unwrap();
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
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn refused(env: &Env, ws: &Path, args: &[&str]) -> String {
    let out = env.run(ws, "alice", args);
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(128), "pyn {args:?}: {err}");
    err
}

fn index_is_empty(ws: &Path) -> bool {
    std::fs::read_to_string(ws.join(".pyn/local_only/state/index.toml"))
        .map_or(true, |text| !text.contains(MAP))
}

/// What a fresh clone sees of the map on the server.
fn published_map(env: &Env, name: &str) -> String {
    let other = env.dir(name);
    env.ok(
        &env.dir("home"),
        "bob",
        &["clone", &env.source(REPO), other.to_str().unwrap()],
    );
    std::fs::read_to_string(other.join(MAP)).unwrap()
}

fn assert_names_the_revisions(err: &str) {
    assert!(
        err.contains(&format!("{MAP}: your changes are on revision 1"))
            && err.contains("has revision 2"),
        "{err}"
    );
}

fn assert_names_the_way_out(err: &str) {
    assert_names_the_revisions(err);
    assert!(
        err.contains("--keep-mine") && err.contains("--take-theirs"),
        "{err}"
    );
}

#[test]
fn the_issue_steps_no_longer_overwrite_the_newer_revision() {
    let (env, ws) = edited_behind();
    let tip = git(&ws, &["rev-parse", "main"]);

    let err = refused(&env, &ws, &["commit", "-a", "-m", "mine"]);
    assert_names_the_way_out(&err);
    assert_eq!(git(&ws, &["rev-parse", "main"]), tip, "no commit was made");
    assert!(index_is_empty(&ws), "nothing was staged");
    assert_eq!(std::fs::read_to_string(ws.join(MAP)).unwrap(), "map mine");

    let out = env.ok(&ws, "alice", &["push"]);
    assert!(out.contains("Everything up-to-date"), "{out}");
    assert_eq!(published_map(&env, "other"), "map two");
}

#[test]
fn a_staged_edit_and_the_staged_and_untracked_forms_are_refused() {
    let (env, ws) = edited_behind();
    let tip = git(&ws, &["rev-parse", "main"]);
    env.ok(&ws, "alice", &["add", MAP]);
    for args in [
        &["commit", "-m", "mine"][..],
        &["commit", "-u", "-m", "mine"],
        &["commit", "-a", "-u", "-m", "mine"],
    ] {
        assert_names_the_way_out(&refused(&env, &ws, args));
    }
    assert_eq!(git(&ws, &["rev-parse", "main"]), tip);
    assert!(!index_is_empty(&ws), "the staged edit stays staged");
}

#[test]
fn amending_with_the_edit_is_refused_and_keeps_the_tip() {
    let (env, ws) = edited_behind();
    std::fs::write(ws.join(NOTES), "notes two").unwrap();
    env.ok(&ws, "alice", &["commit", NOTES, "-m", "notes"]);
    std::fs::write(ws.join(NOTES), "notes three").unwrap();
    env.ok(&ws, "alice", &["add", NOTES]);
    env.ok(&ws, "alice", &["commit", "-m", "notes"]);
    let tip = git(&ws, &["rev-parse", "main"]);

    assert_names_the_way_out(&refused(
        &env,
        &ws,
        &["commit", "--amend", "-a", "--no-edit"],
    ));
    env.ok(&ws, "alice", &["add", MAP]);
    assert_names_the_way_out(&refused(&env, &ws, &["commit", "--amend", "--no-edit"]));
    assert_eq!(git(&ws, &["rev-parse", "main"]), tip);
}

#[test]
fn the_path_form_is_refused_like_the_staged_form() {
    let (env, ws) = edited_behind();
    env.ok(&ws, "alice", &["lock", "--base", "2", MAP]);
    let tip = git(&ws, &["rev-parse", "main"]);
    let err = refused(&env, &ws, &["commit", MAP, "-m", "mine"]);
    assert_names_the_way_out(&err);
    assert_eq!(git(&ws, &["rev-parse", "main"]), tip);
    assert_eq!(published_map(&env, "other"), "map two");
}

#[test]
fn a_deletion_staged_on_an_older_revision_is_refused() {
    let env = start();
    env.seed("alice", MAP, "map one", None);
    let ws = env.dir("ws");
    env.ok(
        &env.dir("home"),
        "alice",
        &[
            "clone",
            "--local-store",
            &env.source(REPO),
            ws.to_str().unwrap(),
        ],
    );
    let ws = pyn_git::canonicalize(&ws).unwrap();
    env.ok(&ws, "alice", &["lock", MAP]);
    env.ok(&ws, "alice", &["rm", MAP]);
    env.ok(&ws, "alice", &["unlock", MAP]);
    env.seed("bob", MAP, "map two", Some(1));
    env.ok(&ws, "alice", &["update"]);
    let tip = git(&ws, &["rev-parse", "main"]);

    let err = refused(&env, &ws, &["commit", "-m", "drop the map"]);
    assert_names_the_way_out(&err);
    assert_eq!(git(&ws, &["rev-parse", "main"]), tip);
}

#[test]
fn push_refuses_a_local_commit_that_holds_an_edit_of_an_older_revision() {
    let (env, ws) = edited_behind();
    std::fs::write(ws.join(MAP), "map one").unwrap();
    env.ok(&ws, "alice", &["update"]);
    env.ok(&ws, "alice", &["lock", MAP]);
    std::fs::write(ws.join(MAP), "map mine").unwrap();
    env.ok(&ws, "alice", &["commit", "-a", "-m", "mine"]);
    set_recorded_base(&ws, 1);
    let tip = git(&ws, &["rev-parse", "refs/remotes/origin/main"]);

    let err = refused(&env, &ws, &["push"]);
    assert!(
        err.contains("rejected") && err.contains("nothing was pushed"),
        "{err}"
    );
    assert_names_the_revisions(&err);
    assert!(err.contains("pyn reset HEAD~<n>"), "{err}");
    assert_eq!(git(&ws, &["rev-parse", "refs/remotes/origin/main"]), tip);
    assert_eq!(published_map(&env, "other"), "map two");

    env.ok(&ws, "alice", &["reset", "HEAD~1"]);
    assert_eq!(std::fs::read_to_string(ws.join(MAP)).unwrap(), "map mine");
    env.ok(&ws, "alice", &["checkout", "--yes", "--", MAP]);
    assert_eq!(std::fs::read_to_string(ws.join(MAP)).unwrap(), "map two");
    let out = env.ok(&ws, "alice", &["push"]);
    assert!(out.contains("Everything up-to-date"), "{out}");
}

/// Alice committed an edit of the map on the head (revision 2) with its lock; nothing is pushed.
fn committed_on_head() -> (Env, PathBuf) {
    let (env, ws) = edited_behind();
    std::fs::write(ws.join(MAP), "map one").unwrap();
    env.ok(&ws, "alice", &["update"]);
    env.ok(&ws, "alice", &["lock", MAP]);
    std::fs::write(ws.join(MAP), "map mine").unwrap();
    env.ok(&ws, "alice", &["commit", "-a", "-m", "mine"]);
    (env, ws)
}

fn records(ws: &Path) -> PathBuf {
    ws.join(".pyn/local_only/state/edit_bases.toml")
}

#[test]
fn a_commit_with_no_record_is_refused_unless_it_is_the_servers_content() {
    let (env, ws) = committed_on_head();
    std::fs::remove_file(records(&ws)).unwrap();
    let err = refused(&env, &ws, &["push"]);
    assert!(
        err.contains(&format!(
            "{MAP}: your copy is not recorded as made on any revision"
        )) && err.contains("has revision 2")
            && err.contains("pyn reset HEAD~<n>"),
        "{err}"
    );
    assert_eq!(published_map(&env, "other"), "map two");

    env.ok(&ws, "alice", &["reset", "HEAD~1"]);
    env.ok(&ws, "alice", &["checkout", "--yes", "--", MAP]);
    std::fs::write(ws.join(MAP), "map three").unwrap();
    env.ok(&ws, "alice", &["commit", "-a", "-m", "three"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(published_map(&env, "again"), "map three");
}

#[test]
fn the_record_follows_the_commit_through_an_amend_and_an_update() {
    let (env, ws) = committed_on_head();
    set_recorded_base(&ws, 1);
    env.ok(&ws, "alice", &["commit", "--amend", "--no-edit"]);
    env.ok(&ws, "alice", &["update"]);
    let err = refused(&env, &ws, &["push"]);
    assert_names_the_revisions(&err);
    assert_eq!(published_map(&env, "other"), "map two");
}

#[test]
fn a_deletion_with_no_record_is_refused_at_push() {
    let (env, ws) = edited_behind();
    env.ok(&ws, "alice", &["checkout", "--yes", "--", MAP]);
    env.ok(&ws, "alice", &["update"]);
    env.ok(&ws, "alice", &["lock", MAP]);
    env.ok(&ws, "alice", &["rm", MAP]);
    env.ok(&ws, "alice", &["commit", "-m", "drop the map"]);
    assert!(records(&ws).exists());
    std::fs::remove_file(records(&ws)).unwrap();
    let err = refused(&env, &ws, &["push"]);
    assert!(
        err.contains(&format!("{MAP}: your copy is not recorded")),
        "{err}"
    );
    assert_eq!(published_map(&env, "other"), "map two");
}

#[test]
fn a_lock_on_a_stale_committed_path_warns_and_push_still_refuses() {
    let (env, ws) = committed_on_head();
    set_recorded_base(&ws, 1);
    let out = env.ok(&ws, "alice", &["lock", MAP]);
    assert!(
        out.contains("warning: your local commit of Content/m.umap was edited on revision 1")
            && out.contains("the server is at revision 2"),
        "{out}"
    );
    assert_names_the_revisions(&refused(&env, &ws, &["push"]));
    assert_eq!(published_map(&env, "other"), "map two");
}

const NEW: &str = "Content/n.umap";

/// Bob published the new map; alice has her own file at the same path that `pyn update` left alone.
fn untracked_over_server() -> (Env, PathBuf) {
    let env = start();
    env.seed("alice", MAP, "map one", None);
    let ws = env.dir("ws");
    env.ok(
        &env.dir("home"),
        "alice",
        &[
            "clone",
            "--local-store",
            &env.source(REPO),
            ws.to_str().unwrap(),
        ],
    );
    let ws = pyn_git::canonicalize(&ws).unwrap();
    env.seed("bob", NEW, "bob's new map", None);
    std::fs::write(ws.join(NEW), "alice's new map").unwrap();
    let out = env.ok(&ws, "alice", &["update"]);
    assert!(out.contains(&format!("skipped {NEW}")), "{out}");
    (env, ws)
}

#[test]
fn an_untracked_file_over_a_server_file_is_refused_and_a_lock_does_not_make_it_current() {
    let (env, ws) = untracked_over_server();
    let tip = git(&ws, &["rev-parse", "main"]);
    for args in [
        &["commit", "-a", "-u", "-m", "mine"][..],
        &["commit", "-u", "-m", "mine"],
    ] {
        let err = refused(&env, &ws, args);
        assert!(
            err.contains(&format!("{NEW}: your copy is not recorded"))
                && err.contains("--keep-mine")
                && err.contains("--take-theirs"),
            "{err}"
        );
    }
    env.ok(&ws, "alice", &["add", NEW]);
    assert!(refused(&env, &ws, &["commit", "-m", "mine"]).contains(NEW));
    env.ok(&ws, "alice", &["lock", NEW]);
    assert!(refused(&env, &ws, &["commit", "-m", "mine"]).contains(NEW));
    assert_eq!(git(&ws, &["rev-parse", "main"]), tip);
    assert_eq!(
        std::fs::read_to_string(ws.join(NEW)).unwrap(),
        "alice's new map"
    );
}

#[test]
fn keeping_mine_or_taking_theirs_resolves_an_untracked_file_over_a_server_file() {
    let (env, ws) = untracked_over_server();
    env.ok(&ws, "alice", &["lock", "--keep-mine", NEW]);
    env.ok(&ws, "alice", &["commit", "-a", "-u", "-m", "mine"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(published_map(&env, "other"), "map one");
    let other = env.dir("other");
    assert_eq!(
        std::fs::read_to_string(other.join(NEW)).unwrap(),
        "alice's new map"
    );

    let (env, ws) = untracked_over_server();
    env.ok(&ws, "alice", &["lock", "--take-theirs", NEW]);
    assert_eq!(
        std::fs::read_to_string(ws.join(NEW)).unwrap(),
        "bob's new map"
    );
    assert_eq!(
        std::fs::read_to_string(ws.join(format!("{NEW}.mine"))).unwrap(),
        "alice's new map"
    );
}

fn log(env: &Env, ws: &Path) -> String {
    env.ok(ws, "alice", &["log", "--oneline"])
}

#[test]
fn a_replay_keeps_an_unrecorded_commit_unrecorded() {
    let (env, ws) = committed_on_head();
    std::fs::remove_file(records(&ws)).unwrap();
    env.seed("bob", NOTES, "notes two", Some(1));
    env.ok(&ws, "alice", &["pull", "--rebase"]);
    let err = refused(&env, &ws, &["push"]);
    assert!(
        err.contains(&format!("{MAP}: your copy is not recorded")),
        "{err}"
    );
    assert_eq!(published_map(&env, "other"), "map two");
}

#[test]
fn a_follow_up_edit_after_an_update_keeps_the_commit_below_it_stale() {
    let (env, ws) = committed_on_head();
    set_recorded_base(&ws, 1);
    env.ok(&ws, "alice", &["update"]);
    std::fs::write(ws.join(MAP), "map again").unwrap();
    env.ok(&ws, "alice", &["commit", "--amend", "-a", "--no-edit"]);
    let err = refused(&env, &ws, &["push"]);
    assert_names_the_revisions(&err);
    assert_eq!(published_map(&env, "other"), "map two");
}

#[test]
fn deleting_committing_and_creating_the_file_again_commits_and_pushes() {
    let env = start();
    env.seed("alice", MAP, "map one", None);
    let ws = env.dir("ws");
    env.ok(
        &env.dir("home"),
        "alice",
        &[
            "clone",
            "--local-store",
            &env.source(REPO),
            ws.to_str().unwrap(),
        ],
    );
    let ws = pyn_git::canonicalize(&ws).unwrap();
    env.ok(&ws, "alice", &["lock", MAP]);
    env.ok(&ws, "alice", &["rm", MAP]);
    env.ok(&ws, "alice", &["commit", "-m", "drop the map"]);
    std::fs::create_dir_all(ws.join("Content")).unwrap();
    std::fs::write(ws.join(MAP), "map again").unwrap();
    env.ok(&ws, "alice", &["commit", "-a", "-u", "-m", "map again"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(published_map(&env, "other"), "map again");
}

#[test]
fn a_record_stays_while_another_branch_still_has_the_commit() {
    let (env, ws) = committed_on_head();
    let mine = log(&env, &ws);
    let mine = mine.split_whitespace().next().unwrap();
    env.ok(&ws, "alice", &["branch", "topic"]);
    env.ok(&ws, "alice", &["reset", "--hard", "--yes", "origin/main"]);
    env.ok(&ws, "alice", &["cherry-pick", "-x", mine]);
    env.ok(&ws, "alice", &["push"]);
    let text = std::fs::read_to_string(records(&ws)).unwrap_or_default();
    assert!(text.contains(MAP), "topic's commit lost its record: {text}");
}

#[test]
fn a_damaged_record_file_is_found_before_the_branch_moves() {
    let (env, ws) = edited_behind();
    env.ok(&ws, "alice", &["checkout", "--yes", "--", MAP]);
    env.ok(&ws, "alice", &["lock", MAP]);
    std::fs::write(ws.join(MAP), "map mine").unwrap();
    let before = log(&env, &ws);
    std::fs::create_dir_all(records(&ws).parent().unwrap()).unwrap();
    std::fs::write(records(&ws), "files = [").unwrap();
    let err = refused(&env, &ws, &["commit", "-a", "-m", "mine"]);
    assert!(
        err.contains("edit_bases.toml") && err.contains("damaged") && err.contains("delete it"),
        "{err}"
    );
    assert_eq!(log(&env, &ws), before, "no commit was made");
}

#[test]
fn a_linked_work_tree_shares_the_records_of_the_commits_in_the_store() {
    let (env, ws) = edited_behind();
    env.ok(&ws, "alice", &["checkout", "--yes", "--", MAP]);
    env.ok(&ws, "alice", &["branch", "side"]);
    let wt = env.dir("wt");
    env.ok(
        &ws,
        "alice",
        &["worktree", "add", wt.to_str().unwrap(), "side"],
    );
    env.ok(&wt, "alice", &["lock", MAP]);
    std::fs::write(wt.join(MAP), "map from the tree").unwrap();
    env.ok(&wt, "alice", &["commit", "-a", "-m", "from the tree"]);
    let out = env.ok(&ws, "alice", &["push", "origin", "side"]);
    assert!(out.contains("side"), "{out}");
}

#[test]
fn a_commit_with_no_record_is_accepted_when_it_has_the_servers_content() {
    let env = start();
    env.seed("alice", MAP, "map one", None);
    let ws = env.dir("ws");
    env.ok(
        &env.dir("home"),
        "alice",
        &[
            "clone",
            "--local-store",
            &env.source(REPO),
            ws.to_str().unwrap(),
        ],
    );
    let ws = pyn_git::canonicalize(&ws).unwrap();
    env.ok(&ws, "alice", &["lock", MAP]);
    std::fs::write(ws.join(MAP), "map two").unwrap();
    env.ok(&ws, "alice", &["commit", "-a", "-m", "same as bob's"]);
    env.ok(&ws, "alice", &["unlock", MAP]);
    env.seed("bob", MAP, "map two", Some(1));
    env.ok(&ws, "alice", &["pull"]);
    env.ok(&ws, "alice", &["lock", MAP]);
    std::fs::remove_file(records(&ws)).unwrap();
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(published_map(&env, "other"), "map two");
}

/// Alice has an unpushed commit of the notes; bob has published revision 2 of the map, and she has pulled it.
fn pulled_over_a_local_commit(pull: &[&str]) -> (Env, PathBuf) {
    let env = start();
    env.seed("alice", MAP, "map one", None);
    env.seed("alice", NOTES, "notes one", None);
    let ws = env.dir("ws");
    env.ok(
        &env.dir("home"),
        "alice",
        &[
            "clone",
            "--local-store",
            &env.source(REPO),
            ws.to_str().unwrap(),
        ],
    );
    let ws = pyn_git::canonicalize(&ws).unwrap();
    std::fs::write(ws.join(NOTES), "notes two").unwrap();
    env.ok(&ws, "alice", &["commit", "-a", "-m", "notes"]);
    env.seed("bob", MAP, "map two", Some(1));
    env.ok(&ws, "alice", pull);
    assert_eq!(std::fs::read_to_string(ws.join(MAP)).unwrap(), "map two");
    (env, ws)
}

const PULLS: [&[&str]; 2] = [&["pull"], &["pull", "--rebase"]];

#[test]
fn a_file_a_pull_brought_over_a_local_commit_can_be_locked_edited_and_pushed() {
    for pull in PULLS {
        let (env, ws) = pulled_over_a_local_commit(pull);
        env.ok(&ws, "alice", &["lock", MAP]);
        std::fs::write(ws.join(MAP), "map three").unwrap();
        env.ok(&ws, "alice", &["commit", "-a", "-m", "three"]);
        std::fs::write(ws.join(MAP), "map four").unwrap();
        env.ok(&ws, "alice", &["commit", "-a", "-m", "four"]);
        env.ok(&ws, "alice", &["push"]);
        assert_eq!(published_map(&env, "other"), "map four", "{pull:?}");
    }
}

#[test]
fn a_file_a_pull_brought_over_a_local_commit_can_be_deleted_and_created_again() {
    for pull in PULLS {
        let (env, ws) = pulled_over_a_local_commit(pull);
        env.ok(&ws, "alice", &["lock", MAP]);
        env.ok(&ws, "alice", &["rm", MAP]);
        env.ok(&ws, "alice", &["commit", "-m", "drop the map"]);
        std::fs::create_dir_all(ws.join("Content")).unwrap();
        std::fs::write(ws.join(MAP), "map again").unwrap();
        env.ok(&ws, "alice", &["commit", "-a", "-u", "-m", "map again"]);
        env.ok(&ws, "alice", &["push"]);
        assert_eq!(published_map(&env, "other"), "map again", "{pull:?}");
    }
}

#[test]
fn a_file_a_merged_local_branch_had_from_the_server_can_be_edited_and_pushed() {
    let (env, ws) = pulled_over_a_local_commit(&["pull"]);
    // main is still at the notes commit; topic has the merge with bob's map and a commit of its own.
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    std::fs::write(ws.join("Source/b.cpp"), "b").unwrap();
    env.ok(&ws, "alice", &["commit", "-a", "-u", "-m", "b"]);
    env.ok(&ws, "alice", &["switch", "main"]);
    env.ok(&ws, "alice", &["reset", "--hard", "--yes", "HEAD~1"]);
    std::fs::write(ws.join("Source/c.cpp"), "c").unwrap();
    env.ok(&ws, "alice", &["commit", "-a", "-u", "-m", "c"]);
    env.ok(&ws, "alice", &["merge", "topic", "-m", "merge topic"]);
    assert_eq!(std::fs::read_to_string(ws.join(MAP)).unwrap(), "map two");
    env.ok(&ws, "alice", &["lock", MAP]);
    std::fs::write(ws.join(MAP), "map three").unwrap();
    env.ok(&ws, "alice", &["commit", "-a", "-m", "three"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(published_map(&env, "other"), "map three");
}

#[test]
fn an_edit_of_the_revision_before_the_one_a_pull_merged_in_is_refused_at_push() {
    let (env, ws) = pulled_over_a_local_commit(&["pull"]);
    env.ok(&ws, "alice", &["lock", MAP]);
    std::fs::write(ws.join(MAP), "map mine").unwrap();
    env.ok(&ws, "alice", &["commit", "-a", "-m", "mine"]);
    set_recorded_base(&ws, 1);
    assert_names_the_revisions(&refused(&env, &ws, &["push"]));
    assert_eq!(published_map(&env, "other"), "map two");
}

#[test]
fn merging_a_local_branch_does_not_record_its_unrecorded_edit() {
    let (env, ws) = committed_on_head();
    std::fs::remove_file(records(&ws)).unwrap();
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    env.ok(&ws, "alice", &["switch", "main"]);
    env.ok(&ws, "alice", &["reset", "--hard", "--yes", "HEAD~1"]);
    std::fs::write(ws.join(NOTES), "notes two").unwrap();
    env.ok(&ws, "alice", &["commit", "-a", "-m", "notes"]);
    env.ok(&ws, "alice", &["merge", "topic", "-m", "merge topic"]);
    let err = refused(&env, &ws, &["push"]);
    assert!(
        err.contains(&format!("{MAP}: your copy is not recorded")),
        "{err}"
    );
    assert_eq!(published_map(&env, "other"), "map two");
}

#[test]
fn a_squash_onto_a_stale_commit_stays_stale() {
    for recorded in [true, false] {
        let (env, ws) = committed_on_head();
        match recorded {
            true => set_recorded_base(&ws, 1),
            false => std::fs::remove_file(records(&ws)).unwrap(),
        }
        env.ok(&ws, "alice", &["update"]);
        std::fs::write(ws.join(MAP), "map again").unwrap();
        env.ok(&ws, "alice", &["commit", "-a", "-m", "fixup! mine"]);
        env.ok(&ws, "alice", &["rebase", "--autosquash"]);
        let tip = log(&env, &ws);
        assert!(!tip.contains("fixup!"), "{tip}");
        let err = refused(&env, &ws, &["push"]);
        match recorded {
            true => assert_names_the_revisions(&err),
            false => assert!(
                err.contains(&format!("{MAP}: your copy is not recorded")),
                "{err}"
            ),
        }
        assert_eq!(published_map(&env, "other"), "map two");
    }
}

/// Runs an interactive rebase that drops the commit `second` and melds `third` into the first one, which conflicts, and
/// concludes it with `content`.
fn resolve_between_local_commits(env: &Env, ws: &Path, content: &str) {
    let seq = env.dir("tools").join("seq.sh");
    std::fs::create_dir_all(seq.parent().unwrap()).unwrap();
    std::fs::write(
        &seq,
        "sed -i -e '/ second$/d' -e '/ third$/s/^pick/fixup/' \"$1\"\n",
    )
    .unwrap();
    let editor = format!("sh {}", seq.display());
    let out = env.run_with_vars(
        ws,
        "alice",
        &["rebase", "-i"],
        "UTC",
        &[("GIT_SEQUENCE_EDITOR", editor.as_str())],
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && err.contains("CONFLICT"), "{err}");
    std::fs::write(ws.join(MAP), content).unwrap();
    env.ok(ws, "alice", &["add", MAP]);
    env.ok(ws, "alice", &["rebase", "--continue"]);
}

#[test]
fn resolving_a_conflict_between_two_local_commits_keeps_the_record_of_the_one_below() {
    for base in [Some(1), None, Some(2)] {
        let (env, ws) = committed_on_head();
        for name in ["second", "third"] {
            std::fs::write(ws.join(MAP), format!("map {name}")).unwrap();
            env.ok(&ws, "alice", &["commit", "-a", "-m", name]);
        }
        match base {
            Some(base) => set_recorded_base(&ws, base),
            None => std::fs::remove_file(records(&ws)).unwrap(),
        }
        resolve_between_local_commits(&env, &ws, "map resolved");
        if base == Some(2) {
            env.ok(&ws, "alice", &["push"]);
            assert_eq!(published_map(&env, "other"), "map resolved");
            continue;
        }
        let err = refused(&env, &ws, &["push"]);
        match base {
            Some(_) => assert_names_the_revisions(&err),
            None => assert!(
                err.contains(&format!("{MAP}: your copy is not recorded")),
                "{err}"
            ),
        }
        assert_eq!(published_map(&env, "other"), "map two");
    }
}

#[test]
fn a_push_drops_its_records_only_once_it_has_the_workspace_to_itself() {
    let (env, ws) = committed_on_head();
    let state = ws.join(".pyn/local_only/state");
    let other = std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(state.join("workspace.lock"))
        .unwrap();
    other.lock().unwrap();
    let before = std::fs::read_to_string(records(&ws)).unwrap();
    let store = ws.join(".pyn/local_only/store/refs");
    let at = |name: &str| std::fs::read_to_string(store.join(name)).unwrap();
    let mine = at("heads/main");
    let push = env.spawn(&ws, "alice", &["push"]);
    let begun = std::time::Instant::now();
    while at("remotes/origin/main") != mine {
        assert!(begun.elapsed().as_secs() < 60, "the push did not arrive");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    // Long enough for a push that does not wait for the lock to have rewritten the file.
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(std::fs::read_to_string(records(&ws)).unwrap(), before);
    other.unlock().unwrap();
    let out = push.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(!records(&ws).exists());
}

/// The newer version is in a server commit that `HEAD` reaches only through a merge's second parent.
#[test]
fn a_newer_version_merged_in_refuses_an_older_copy() {
    let env = start();
    env.seed("alice", MAP, "map one", None);
    env.seed("alice", NOTES, "notes one", None);
    let ws = env.dir("ws");
    let source = env.source(REPO);
    env.ok(
        &env.dir("home"),
        "alice",
        &["clone", "--local-store", &source, ws.to_str().unwrap()],
    );
    let ws = pyn_git::canonicalize(&ws).unwrap();
    env.server_branch(&ws, "alice", "feature");
    env.ok(&ws, "alice", &["lock", MAP]);
    std::fs::write(ws.join(MAP), "map two").unwrap();
    env.ok(&ws, "alice", &["commit", "-a", "-m", "map two"]);
    env.ok(&ws, "alice", &["push"]);
    env.ok(&ws, "alice", &["switch", "main"]);
    env.seed("alice", NOTES, "notes two", Some(1));
    env.ok(&ws, "alice", &["pull"]);
    env.ok(&ws, "alice", &["switch", "-c", "side"]);
    env.ok(&ws, "alice", &["merge", "origin/feature", "-m", "join"]);
    env.ok(&ws, "alice", &["switch", "main"]);
    env.ok(&ws, "alice", &["edit", MAP]);
    std::fs::write(ws.join(MAP), "map mine").unwrap();
    env.ok(&ws, "alice", &["reset", "--soft", "side"]);

    let err = refused(&env, &ws, &["commit", "-a", "-m", "mine"]);
    assert!(err.contains(MAP), "{err}");
}
