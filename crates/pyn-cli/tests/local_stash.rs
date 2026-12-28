//! `pyn stash` on a pyn repository's local store. With no server every step is also taken by real git, and the files,
//! the status, the list and the exit codes must agree; with one, the rules for locks are tested.

use crate::common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use common::twin::{Twin, files, text};
use common::{Env, REPO, make_writable, start, start_with_clock};
use pyn_core::ManualClock;

/// The lines of `stash list` without the commit ids, which differ between the two.
fn listed(out: &str) -> Vec<String> {
    let word = |w: &str| w.len() >= 7 && w.bytes().all(|b| b.is_ascii_hexdigit());
    out.lines()
        .map(|l| {
            let kept: Vec<&str> = l.split(' ').filter(|w| !word(w)).collect();
            kept.join(" ")
        })
        .collect()
}

/// The lines of a porcelain status. pyn shows a changed type as a change, and a file that is deleted only in the
/// staging area on one line.
fn status(out: &str) -> Vec<String> {
    let mut lines = Vec::new();
    for line in out.lines() {
        match line.split_at(3) {
            (" T ", path) => lines.push(format!(" M {path}")),
            ("DM ", path) => lines.extend([format!("D  {path}"), format!("?? {path}")]),
            _ => lines.push(line.to_string()),
        }
    }
    lines.sort();
    lines
}

/// The same files, staged and unstaged changes and list of stashes in both.
fn same(t: &Twin) {
    t.same_trees();
    assert_eq!(
        status(&t.pyn_ok(&["status", "--porcelain"])),
        status(&t.git_ok(&["status", "--porcelain", "-uall"]))
    );
    same_list(t);
}

fn same_list(t: &Twin) {
    assert_eq!(
        listed(&t.pyn_ok(&["stash", "list"])),
        listed(&t.git_ok(&["stash", "list"]))
    );
}

fn twin() -> Twin {
    let t = Twin::sha1();
    for (path, text) in [
        ("t", "a\nb\nc\nd\ne\nf\ng\nh\n"),
        ("gone", "x\n"),
        ("dir/in", "in\n"),
        ("run.sh", "#!/bin/sh\n"),
    ] {
        t.write(path, text);
    }
    t.write("bin", [0u8, 1, 2, 255, 0, 10]);
    t.step(&["add", "."]);
    t.step(&["commit", "-m", "base"]);
    t
}

/// Staged, unstaged and both in one file; a new file, a deletion, a mode change, a link and a binary file.
fn many_changes(t: &Twin) {
    t.write("t", "A\nb\nc\nd\ne\nf\ng\nh\n");
    t.step(&["add", "t"]);
    t.write("t", "A\nb\nc\nd\ne\nf\ng\nH\n");
    t.write("new", "new\n");
    t.step(&["add", "new"]);
    t.write("bin", [9u8, 0, 9, 254]);
    t.each(|dir| {
        fs::remove_file(dir.join("gone")).unwrap();
        fs::set_permissions(dir.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::remove_file(dir.join("dir/in")).unwrap();
        std::os::unix::fs::symlink("../t", dir.join("dir/in")).unwrap();
    });
    t.write("extra/untracked", "u\n");
}

#[test]
fn every_kind_of_change_is_saved_and_comes_back() {
    for push in [
        &["stash"][..],
        &["stash", "push", "-m", "with a message"],
        &["stash", "-u"],
        &["stash", "-k"],
        &["stash", "push", "-k", "-u"],
    ] {
        for index in [false, true] {
            let t = twin();
            many_changes(&t);
            t.step(push);
            same(&t);
            let pop: &[&str] = match index {
                true => &["stash", "pop", "--index"],
                false => &["stash", "pop"],
            };
            t.both(pop);
            same(&t);
        }
    }
}

#[test]
fn apply_keeps_the_entry_and_entries_are_numbered_from_the_newest() {
    let t = twin();
    for n in ["1", "2", "3"] {
        t.write("gone", n);
        t.step(&["stash", "push", "-m", n]);
    }
    same(&t);
    t.step(&["stash", "apply", "stash@{2}"]);
    same(&t);
    t.step(&["reset", "--hard"]);
    t.step(&["stash", "drop", "1"]);
    same(&t);
    t.step(&["stash", "pop", "stash@{1}"]);
    same(&t);
    for (args, code) in [
        (&["stash", "pop", "stash@{4}"][..], 128),
        (&["stash", "drop", "7"], 128),
        (&["stash", "apply", "nothing"], 1),
        (&["stash", "branch"], 1),
        (&["stash", "clear", "extra"], 1),
    ] {
        t.refuses(args, code);
        same(&t);
    }
    t.step(&["stash", "clear"]);
    same(&t);
    for args in [["stash", "pop"], ["stash", "drop"], ["stash", "show"]] {
        t.refuses(&args, 1);
    }
    assert!(!t.store().join("refs/stash").exists());
    assert!(!t.store().join("logs/refs/stash").exists());
}

#[test]
fn the_reflog_of_a_stash_is_an_unbroken_chain_after_a_drop() {
    let t = twin();
    for n in ["1", "2", "3"] {
        t.write("gone", n);
        t.step(&["stash"]);
    }
    t.step(&["stash", "drop", "stash@{1}"]);
    let log = fs::read_to_string(t.store().join("logs/refs/stash")).unwrap();
    let ends: Vec<Vec<&str>> = log
        .lines()
        .map(|l| l.split(' ').take(2).collect())
        .collect();
    assert_eq!(ends.len(), 2);
    assert!(ends[0][0].bytes().all(|b| b == b'0'));
    assert_eq!(ends[0][1], ends[1][0]);
    let top = fs::read_to_string(t.store().join("refs/stash")).unwrap();
    assert_eq!(top.trim(), ends[1][1]);
}

#[test]
fn only_the_named_paths_are_stashed() {
    let t = twin();
    many_changes(&t);
    t.step(&["stash", "push", "--", "t", "dir"]);
    same(&t);
    t.step(&["stash", "push", "gone"]);
    same(&t);
    t.step(&["stash", "push", "-u", "-m", "new folder", "--", "extra"]);
    same(&t);
    t.refuses(&["stash", "push", "--", "no-such-file"], 1);
    same(&t);
    t.step(&["stash", "push", "gone"]);
    same(&t);
    for _ in 0..3 {
        t.step(&["stash", "pop"]);
        same(&t);
    }

    let t = twin();
    t.write("t", "staged\n");
    t.write("gone", "staged too\n");
    t.step(&["add", "."]);
    t.write("t", "and edited\n");
    t.step(&["stash", "push", "-k", "--", "t"]);
    same(&t);
}

#[test]
fn only_what_is_staged_is_stashed() {
    let t = twin();
    many_changes(&t);
    t.step(&["stash", "push", "--staged"]);
    same(&t);
    t.refuses(&["stash", "pop", "--index"], 1);
    same(&t);
    t.step(&["checkout", "--", "t"]);
    t.step(&["stash", "pop", "--index"]);
    same(&t);

    let t = twin();
    t.write("gone", "edited\n");
    t.refuses(&["stash", "push", "--staged"], 1);
    same(&t);
    t.refuses(&["stash", "push", "--staged", "-u"], 1);
    t.step(&["add", "gone"]);
    t.step(&["stash", "-S"]);
    same(&t);

    // Staged and edited again on one line: the stash is saved, and the file is left alone.
    t.write("gone", "one\n");
    t.step(&["add", "gone"]);
    t.write("gone", "two\n");
    t.refuses(&["stash", "push", "--staged"], 1);
    same(&t);
}

#[test]
fn staged_paths_can_be_named() {
    let t = twin();
    t.write("t", "1\n");
    t.write("gone", "2\n");
    t.pyn_ok(&["add", "."]);
    t.pyn_ok(&["stash", "push", "--staged", "t"]);
    assert_eq!(t.pyn_ok(&["status", "--porcelain"]), "M  gone\n");
    assert_eq!(t.pyn_ok(&["stash", "show", "--name-only"]), "t\n");
}

#[test]
fn a_conflict_marks_the_file_and_keeps_the_entry() {
    let t = twin();
    t.write("t", "A\nb\nc\nd\ne\nf\ng\nh\n");
    t.write("gone", "clean\n");
    t.step(&["stash"]);
    t.commit("t", "Q\nb\nc\nd\ne\nf\ng\nh\n", "other");
    t.stops(&["stash", "pop"]);
    same_list(&t);
    let (pyn, git) = t.trees();
    assert_eq!(pyn["gone"], git["gone"]);
    for side in [
        "<<<<<<< Updated upstream\\nQ",
        "\\nA\\n>>>>>>> Stashed changes",
    ] {
        assert!(pyn["t"].contains(side) && git["t"].contains(side), "{side}");
    }
    let shown = t.pyn_ok(&["status", "--porcelain"]);
    assert_eq!(
        shown, "M  gone\nUU t\n",
        "what merged is staged, the conflict is unmerged"
    );

    // Put right and dropped, the work goes on.
    t.refuses(&["checkout", "--", "t"], 1);
    t.refuses(&["restore", "t"], 1);
    t.step(&["restore", "--staged", "--worktree", "t"]);
    t.pyn_ok(&["add", "t"]);
    t.pyn_ok(&["restore", "--staged", "gone"]);
    t.pyn_ok(&["checkout", "--", "gone"]);
    t.pyn_ok(&["stash", "drop"]);
    assert_eq!(t.pyn_ok(&["status", "--porcelain"]), "");
}

#[test]
fn a_binary_file_and_a_deleted_one_conflict_without_losing_a_side() {
    let t = twin();
    t.write("bin", [1u8, 0, 1]);
    t.write("gone", "edited\n");
    t.step(&["stash"]);
    t.write("bin", [2u8, 0, 2]);
    t.step(&["add", "bin"]);
    t.step(&["rm", "gone"]);
    t.step(&["commit", "-m", "other"]);
    t.stops(&["stash", "pop"]);
    t.same_trees();
    same_list(&t);
}

#[test]
fn local_changes_and_untracked_files_in_the_way_are_not_overwritten() {
    let t = twin();
    t.write("gone", "one\n");
    t.write("new", "stashed\n");
    t.step(&["add", "new"]);
    t.step(&["stash"]);
    t.write("gone", "two\n");
    t.refuses(&["stash", "pop"], 1);
    same(&t);
    t.step(&["checkout", "--", "gone"]);
    t.write("new", "in the way\n");
    t.refuses(&["stash", "pop"], 1);
    same(&t);
    t.each(|dir| fs::remove_file(dir.join("new")).unwrap());
    t.step(&["stash", "pop"]);
    same(&t);

    let t = twin();
    t.write("u", "stashed\n");
    t.write("w", "free\n");
    t.write("gone", "edited\n");
    t.step(&["stash", "-u"]);
    t.write("u", "in the way\n");
    t.refuses(&["stash", "pop"], 1);
    same(&t);
    assert_eq!(fs::read_to_string(t.pyn.join("u")).unwrap(), "in the way\n");
}

#[test]
fn a_stash_merges_with_what_was_committed_and_staged_since() {
    let t = twin();
    t.write("t", "A\nb\nc\nd\ne\nf\ng\nh\n");
    t.step(&["add", "t"]);
    t.step(&["stash"]);
    t.commit("t", "a\nb\nc\nd\ne\nf\ng\nH\n", "other end");
    t.step(&["stash", "apply", "--index"]);
    same(&t);
    t.step(&["reset", "--hard"]);
    t.write("gone", "staged meanwhile\n");
    t.step(&["add", "gone"]);
    t.step(&["stash", "apply"]);
    same(&t);
    t.step(&["reset", "--hard"]);
    t.write("t", "Z\nb\nc\nd\ne\nf\ng\nH\n");
    t.step(&["add", "t"]);
    t.refuses(&["stash", "apply", "--index"], 1);
    same(&t);
}

#[test]
fn files_untracked_by_hand_and_files_added_and_deleted() {
    for (index, edit) in [(false, false), (true, true)] {
        let t = twin();
        t.step(&["rm", "--cached", "gone"]);
        if edit {
            t.write("gone", "edited\n");
        }
        t.write("new", "n\n");
        t.step(&["add", "new"]);
        t.each(|dir| fs::remove_file(dir.join("new")).unwrap());
        t.step(&["stash"]);
        same(&t);
        let pop: &[&str] = match index {
            true => &["stash", "pop", "--index"],
            false => &["stash", "pop"],
        };
        t.step(pop);
        same(&t);
    }
}

#[test]
fn a_file_taken_out_of_the_staging_area_comes_back_with_untracked_files() {
    let t = twin();
    t.step(&["rm", "--cached", "gone"]);
    t.step(&["stash", "-k", "-u"]);
    assert!(!t.pyn.join("gone").exists());
    t.step(&["stash", "pop"]);
    same(&t);
    assert_eq!(fs::read_to_string(t.pyn.join("gone")).unwrap(), "x\n");
}

#[test]
fn a_stash_becomes_a_branch_where_it_was_made() {
    let t = twin();
    many_changes(&t);
    t.step(&["stash", "-u"]);
    t.commit("t", "conflicting\n", "other");
    t.refuses(&["stash", "branch", "main"], 1);
    same(&t);
    t.step(&["stash", "branch", "from-stash"]);
    same(&t);
    assert_eq!(t.pyn_ok(&["branch", "--show-current"]), "from-stash\n");

    // What `-k` left staged is no change in the way.
    let t = twin();
    t.write("new", "new\n");
    t.step(&["add", "new"]);
    t.step(&["stash", "-k"]);
    t.step(&["stash", "branch", "kept"]);
    same(&t);

    // Neither is an edit of a file the stash leaves as it is.
    let t = twin();
    t.write("t", "staged\n");
    t.step(&["add", "t"]);
    t.step(&["stash", "-k"]);
    t.write("t", "edited since\n");
    t.step(&["stash", "branch", "edited"]);
    same(&t);

    // What is a folder here is a file in the stash, and the other way round.
    let t = twin();
    t.each(|dir| {
        fs::remove_file(dir.join("gone")).unwrap();
        fs::remove_dir_all(dir.join("dir")).unwrap();
    });
    t.write("gone/in", "folder\n");
    t.write("dir", "file\n");
    t.step(&["add", "-A"]);
    t.step(&["stash"]);
    t.commit("t", "later\n", "other");
    t.step(&["stash", "branch", "swapped"]);
    same(&t);
}

#[test]
fn nothing_to_save_and_no_commit_yet() {
    let t = Twin::sha1();
    t.write("a", "a\n");
    t.step(&["add", "a"]);
    t.refuses(&["stash"], 1);
    same(&t);
    t.step(&["stash", "clear"]);
    t.step(&["commit", "-m", "one"]);
    t.step(&["stash"]);
    t.write("untracked", "u");
    t.step(&["stash"]);
    same(&t);
    t.step(&["stash", "-u", "-q"]);
    let out = t.run_pyn(&["stash", "pop", "-q"]);
    assert!(out.status.success() && out.stdout.is_empty() && out.stderr.is_empty());
    assert_eq!(fs::read_to_string(t.pyn.join("untracked")).unwrap(), "u");
}

#[test]
fn a_stash_is_shown_like_a_commit() {
    let t = twin();
    t.write("t", "A\nb\nc\nd\ne\nf\ng\nh\n");
    t.write("bin", [7u8, 0]);
    t.write("u", "u\n");
    t.each(|dir| fs::remove_file(dir.join("gone")).unwrap());
    t.step(&["stash", "-u"]);
    for args in [
        &["stash", "show", "--name-status"][..],
        &["stash", "show", "--numstat", "stash@{0}"],
        &["stash", "show", "--name-only", "-u"],
        &["stash", "show", "--name-only", "--only-untracked"],
    ] {
        assert_eq!(t.pyn_ok(args), t.git_ok(args), "{args:?}");
    }
    let patch = t.pyn_ok(&["stash", "show", "-p"]);
    assert!(patch.contains("-a\n+A\n") && patch.contains("deleted file"));
    assert!(
        t.pyn_ok(&["show", "--no-patch", "stash@{0}"])
            .contains("WIP on main")
    );
    assert_eq!(
        t.pyn_ok(&["show", "stash@{0}:t"]),
        "A\nb\nc\nd\ne\nf\ng\nh\n"
    );
}

#[test]
fn choosing_hunks_is_refused_and_changes_nothing() {
    let t = twin();
    t.write("gone", "edited\n");
    let out = t.run_pyn(&["stash", "-p"]);
    assert_eq!(out.status.code(), Some(129));
    assert!(text(&out.stderr).contains("hunks"));
    assert_eq!(t.pyn_ok(&["stash", "list"]), "");
    assert_eq!(fs::read_to_string(t.pyn.join("gone")).unwrap(), "edited\n");
}

#[test]
fn real_git_reads_the_stash_and_keeps_it() {
    let t = twin();
    many_changes(&t);
    t.pyn_ok(&["stash", "-u"]);
    let parents = t.on_store(&["log", "-1", "--format=%P", "refs/stash"]);
    assert_eq!(parents.split_whitespace().count(), 3);
    t.on_store(&["fsck", "--strict"]);
    t.commit("another", "1", "another");
    t.on_store(&["gc", "-q", "--prune=now"]);
    t.pyn_ok(&["stash", "pop", "--index"]);
}

fn read_only(dir: &Path, on: bool) {
    let mode = if on { 0o555 } else { 0o755 };
    fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
}

fn is_root() -> bool {
    std::os::unix::fs::MetadataExt::uid(&fs::metadata("/proc/self").unwrap()) == 0
}

#[test]
fn a_push_and_a_pop_that_fail_half_way_lose_nothing() {
    if is_root() {
        return;
    }
    let t = twin();
    t.write("dir/in", "edited in\n");
    t.write("t", "edited t\n");
    t.write("bin", "edited bin\n");
    let before = files(&t.pyn);
    let dir = t.pyn.join("dir");
    read_only(&dir, true);
    let out = t.run_pyn(&["stash"]);
    read_only(&dir, false);
    assert!(!out.status.success());
    assert_eq!(t.pyn_ok(&["stash", "list"]).lines().count(), 1);

    t.pyn_ok(&["reset", "--hard", "--yes"]);
    read_only(&dir, true);
    let out = t.run_pyn(&["stash", "pop"]);
    read_only(&dir, false);
    assert!(!out.status.success());
    assert_eq!(t.pyn_ok(&["stash", "list"]).lines().count(), 1);

    t.pyn_ok(&["reset", "--hard", "--yes"]);
    t.pyn_ok(&["stash", "pop"]);
    assert_eq!(files(&t.pyn), before);
}

#[test]
fn a_push_and_a_pop_that_are_killed_lose_nothing() {
    let t = Twin::new();
    const COUNT: usize = 300;
    let name = |n: usize| format!("f{n:03}");
    for n in 0..COUNT {
        fs::write(t.pyn.join(name(n)), format!("base {n}\n")).unwrap();
    }
    t.pyn_ok(&["add", "."]);
    t.pyn_ok(&["commit", "-m", "base"]);
    let edit = || {
        for n in 0..COUNT {
            fs::write(t.pyn.join(name(n)), format!("edit {n}\n")).unwrap();
        }
    };
    edit();
    let edited = files(&t.pyn);

    let saved = t.store().join("refs/stash");
    let mut push = t.pyn_command(&["stash"]).spawn().unwrap();
    while !saved.exists() && push.try_wait().unwrap().is_none() {
        std::thread::yield_now();
    }
    push.kill().unwrap();
    push.wait().unwrap();
    assert_eq!(t.pyn_ok(&["stash", "list"]).lines().count(), 1);

    t.pyn_ok(&["reset", "--hard", "--yes"]);
    let first = t.pyn.join(name(0));
    let mut pop = t.pyn_command(&["stash", "pop"]).spawn().unwrap();
    while fs::read_to_string(&first).is_ok_and(|s| s.starts_with("base"))
        && pop.try_wait().unwrap().is_none()
    {
        std::thread::yield_now();
    }
    pop.kill().unwrap();
    let finished = pop.wait().unwrap().success();
    if !finished && !t.pyn_ok(&["stash", "list"]).is_empty() {
        t.pyn_ok(&["reset", "--hard", "--yes"]);
        t.pyn_ok(&["stash", "pop"]);
    }
    t.pyn_ok(&["add", "-u"]);
    assert_eq!(files(&t.pyn), edited);
}

#[test]
fn stashes_made_at_the_same_time_are_all_listed() {
    let t = twin();
    let mut made = 0;
    for round in 0..5 {
        t.write("gone", format!("{round}"));
        t.write("t", format!("{round}"));
        let mut running = [
            t.pyn_command(&["stash", "push", "gone"]).spawn().unwrap(),
            t.pyn_command(&["stash", "push", "t"]).spawn().unwrap(),
        ];
        made += running
            .iter_mut()
            .filter_map(|c| c.wait().unwrap().success().then_some(()))
            .count();
        t.pyn_ok(&["reset", "--hard", "--yes"]);
    }
    let list = t.pyn_ok(&["stash", "list"]).lines().count();
    assert!(list >= 5 && list <= made, "{list} of {made}");
}

/// `side` changes the first line of `t` and adds `s`; `main` has a commit of its own when `diverged`.
fn two_branches(diverged: bool) -> Twin {
    let t = twin();
    t.step(&["switch", "-c", "side"]);
    t.write("s", "s\n");
    t.step(&["add", "s"]);
    t.commit("t", "S\nb\nc\nd\ne\nf\ng\nh\n", "side");
    t.step(&["switch", "main"]);
    if diverged {
        t.commit("m", "m\n", "main");
    }
    t
}

/// Edits that merge with `side`: staged, unstaged, a new file and a deleted one.
fn edits(t: &Twin) {
    t.write("t", "a\nb\nc\nd\ne\nf\ng\nH\n");
    t.write("bin", "staged");
    t.write("new", "new\n");
    t.step(&["add", "bin", "new"]);
    t.each(|dir| fs::remove_file(dir.join("gone")).unwrap());
}

#[test]
fn autostash_carries_changes_over_a_merge_and_a_rebase() {
    for diverged in [false, true] {
        let t = two_branches(diverged);
        edits(&t);
        t.step(&["merge", "--autostash", "side"]);
        same(&t);
    }
    let t = two_branches(true);
    edits(&t);
    t.stops(&["rebase", "side"]);
    same(&t);
    t.step(&["rebase", "--autostash", "side"]);
    same(&t);
    assert_eq!(t.pyn_ok(&["stash", "list"]), "");

    let t = two_branches(true);
    t.step(&["config", "merge.autoStash", "true"]);
    edits(&t);
    t.step(&["merge", "side"]);
    same(&t);
}

#[test]
fn an_autostash_waits_for_a_merge_that_stops() {
    for end in [&["merge", "--abort"][..], &["commit", "-m", "merged"]] {
        let t = two_branches(true);
        t.commit("t", "M\nb\nc\nd\ne\nf\ng\nh\n", "conflict");
        edits_elsewhere(&t);
        t.stops(&["merge", "--autostash", "side"]);
        assert_eq!(files(&t.pyn)["gone"], "file x\\n", "still aside");
        if end[0] == "commit" {
            t.write("t", "both\n");
            t.step(&["add", "t"]);
        }
        t.step(end);
        same(&t);
        assert_eq!(fs::read_to_string(t.pyn.join("gone")).unwrap(), "edited\n");
    }
}

fn edits_elsewhere(t: &Twin) {
    t.write("gone", "edited\n");
}

#[test]
fn an_autostash_that_does_not_apply_stays_on_the_list() {
    for command in ["merge", "rebase"] {
        let t = two_branches(true);
        t.write("t", "MINE\nb\nc\nd\ne\nf\ng\nh\n");
        t.step(&[command, "--autostash", "side"]);
        same_list(&t);
        assert_eq!(t.pyn_ok(&["stash", "list"]), "stash@{0}: autostash\n");
        t.step(&["reset", "--hard"]);
        t.step(&["stash", "branch", "mine"]);
        same(&t);
    }
}

#[test]
fn an_autostash_that_fails_while_it_is_made_comes_back() {
    if is_root() {
        return;
    }
    let t = two_branches(true);
    edits(&t);
    t.write("dir/in", "edited in\n");
    t.pyn_ok(&["add", "t"]);
    let (before, status) = (files(&t.pyn), t.pyn_ok(&["status", "--porcelain"]));
    let dir = t.pyn.join("dir");
    read_only(&dir, true);
    let out = t.run_pyn(&["rebase", "--autostash", "side"]);
    read_only(&dir, false);
    assert!(!out.status.success());
    assert_eq!(files(&t.pyn), before);
    assert_eq!(t.pyn_ok(&["status", "--porcelain"]), status);
    assert!(!t.pyn_ok(&["status"]).contains("rebase --abort"));
    assert_eq!(t.pyn_ok(&["stash", "list"]), "");
}

#[test]
fn a_stash_ends_a_rename_that_was_cut_off() {
    for args in [&["stash"][..], &["stash", "branch", "fresh"]] {
        let t = twin();
        t.write("t", "stashed\n");
        t.pyn_ok(&["stash"]);
        // Killed between the two names: the branch is gone and its new name is there.
        let refs = t.store().join("refs");
        let heads = refs.join("heads");
        fs::create_dir_all(refs.join("renaming")).unwrap();
        fs::rename(heads.join("main"), refs.join("renaming").join("main")).unwrap();
        fs::create_dir(heads.join("main")).unwrap();
        fs::copy(
            refs.join("renaming").join("main"),
            heads.join("main").join("x"),
        )
        .unwrap();
        if args.len() == 1 {
            t.write("gone", "edited\n");
        }
        t.pyn_ok(args);
        let (on, entries, line) = match args.len() {
            1 => ("main/x\n", 2, "reset: moving to HEAD"),
            _ => ("fresh\n", 0, "moving from main/x to fresh"),
        };
        assert_eq!(t.pyn_ok(&["branch", "--show-current"]), on);
        let listed = t.pyn_ok(&["stash", "list"]);
        assert_eq!(listed.lines().count(), entries, "{listed}");
        let head = t.on_store(&["symbolic-ref", "HEAD"]);
        assert_eq!(head, format!("refs/heads/{on}"));
        let log = t.pyn_ok(&["reflog", "-n", "1"]);
        assert!(log.contains(line), "{log}");
        assert!(!refs.join("renaming").join("main").exists());
    }
}

fn aside(t: &Twin) -> PathBuf {
    t.pyn.join(".pyn/local_only/state/autostash")
}

#[test]
fn an_autostash_cut_off_at_any_step_comes_back_as_it_was() {
    // How many of the files the stopped command had put back to the last commit.
    for done in 0..3 {
        let t = twin();
        many_changes(&t);
        let (before, status) = (files(&t.pyn), t.pyn_ok(&["status", "--porcelain"]));
        t.pyn_ok(&["stash"]);
        let id = fs::read_to_string(t.store().join("refs/stash")).unwrap();
        t.pyn_ok(&["stash", "pop", "--index"]);
        fs::write(aside(&t), id).unwrap();
        for path in ["bin", "t"].iter().take(done) {
            let out = t.run_pyn(&["show", &format!("main:{path}")]);
            assert!(out.status.success(), "{}", text(&out.stderr));
            fs::write(t.pyn.join(path), out.stdout).unwrap();
        }
        for args in [
            &["merge", "main"][..],
            &["stash"],
            &["stash", "branch", "x"],
        ] {
            let out = t.run_pyn(args);
            assert!(!out.status.success(), "{args:?} would bury the changes");
        }
        assert!(t.pyn_ok(&["status"]).contains("rebase --abort"));
        t.pyn_ok(&["rebase", "--abort"]);
        assert_eq!(files(&t.pyn), before, "{done}");
        assert_eq!(t.pyn_ok(&["status", "--porcelain"]), status, "{done}");
        assert!(!aside(&t).exists());
        assert_eq!(t.pyn_ok(&["stash", "list"]), "");
    }
}

#[test]
fn an_autostash_cut_off_once_it_was_merged_back_is_finished() {
    let t = two_branches(false);
    edits(&t);
    t.pyn_ok(&["stash"]);
    let id = fs::read_to_string(t.store().join("refs/stash")).unwrap();
    t.pyn_ok(&["merge", "side"]);
    t.pyn_ok(&["stash", "pop"]);
    let (before, status) = (files(&t.pyn), t.pyn_ok(&["status", "--porcelain"]));
    assert_eq!(before["t"], "file S\\nb\\nc\\nd\\ne\\nf\\ng\\nH\\n");
    fs::write(aside(&t), id).unwrap();
    t.pyn_ok(&["rebase", "--abort"]);
    assert_eq!(files(&t.pyn), before);
    assert_eq!(t.pyn_ok(&["status", "--porcelain"]), status);
    assert!(!aside(&t).exists());
}

/// Writes the aside file as pyn did before it kept stashes: the files as a plain commit on the tip.
fn aside_as_before(t: &Twin) {
    let saved = t.on_store(&["rev-parse", "refs/stash"]);
    let saved = saved.trim();
    let tree = format!("{saved}^{{tree}}");
    let args = ["commit-tree", &tree, "-p", "main", "-m", "aside"];
    let who = [
        "-c",
        "user.name=autostash",
        "-c",
        "user.email=autostash@pyn.invalid",
    ];
    let id = t.on_store(&[&who[..], &args].concat());
    t.pyn_ok(&["stash", "clear"]);
    fs::write(aside(t), id).unwrap();
}

#[test]
fn an_autostash_of_an_older_pyn_comes_back_or_becomes_a_stash() {
    for quit in [false, true] {
        let t = twin();
        t.write("t", "mine\n");
        t.write("fresh", "new\n");
        fs::remove_file(t.pyn.join("gone")).unwrap();
        t.pyn_ok(&["add", "fresh"]);
        let (before, status) = (files(&t.pyn), t.pyn_ok(&["status", "--porcelain"]));
        t.pyn_ok(&["stash"]);
        aside_as_before(&t);
        match quit {
            true => {
                t.pyn_ok(&["rebase", "--quit"]);
                t.pyn_ok(&["stash", "pop"]);
            }
            false => drop(t.pyn_ok(&["rebase", "--abort"])),
        }
        assert_eq!(files(&t.pyn), before);
        assert_eq!(t.pyn_ok(&["status", "--porcelain"]), status);
        assert!(!aside(&t).exists());
        assert_eq!(t.pyn_ok(&["stash", "list"]), "");
    }
}

/// Links as a virtual environment has them, and others that lead out of the repository or nowhere.
fn link_out(dir: &Path) {
    fs::create_dir_all(dir.join(".venv/bin")).unwrap();
    for (name, to) in [
        (".venv/bin/python", "/usr/bin/python3"),
        (".venv/up", "../../elsewhere"),
        (".venv/odd", "C:\\x\ty"),
    ] {
        std::os::unix::fs::symlink(to, dir.join(name)).unwrap();
    }
}

#[test]
fn a_link_comes_back_wherever_it_points() {
    for args in [&["stash", "-u"][..], &["stash"], &["stash", "--staged"]] {
        let t = twin();
        t.write("t", "mine\n");
        t.each(link_out);
        if args != ["stash", "-u"] {
            t.step(&["add", "."]);
        }
        let before = files(&t.pyn);
        t.step(args);
        same(&t);
        assert!(!t.pyn.join(".venv").exists());
        t.step(&["stash", "pop"]);
        same(&t);
        assert_eq!(files(&t.pyn), before);
    }

    let t = two_branches(true);
    t.each(|dir| {
        fs::remove_file(dir.join("t")).unwrap();
        std::os::unix::fs::symlink("/usr/bin/env", dir.join("t")).unwrap();
    });
    t.step(&["rebase", "--autostash", "HEAD~1"]);
    same(&t);
    let to = fs::read_link(t.pyn.join("t")).unwrap();
    assert_eq!(to, Path::new("/usr/bin/env"));
}

#[test]
fn what_could_not_be_written_back_is_not_stashed() {
    let t = twin();
    t.write("t", "mine\n");
    let refused = |args: &[&str]| {
        let before = files(&t.pyn);
        let out = t.run_pyn(args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(text(&out.stderr).contains("nothing was changed"));
        assert_eq!(files(&t.pyn), before);
        assert_eq!(t.pyn_ok(&["stash", "list"]), "");
    };
    for name in ["caf\u{e9}", "cafe\u{301}"] {
        fs::write(t.pyn.join(name), "x").unwrap();
    }
    if fs::read_dir(&t.pyn).unwrap().count() > 7 {
        refused(&["stash", "-u"]);
    }
    t.pyn_ok(&["stash"]);
}

#[test]
fn the_folder_the_command_runs_in_stays() {
    let t = twin();
    t.write("fresh/a", "a\n");
    let here = t.pyn.join("fresh");
    for args in [&["stash", "-u"][..], &["stash", "pop"]] {
        let out = t.pyn_command(args).current_dir(&here).output().unwrap();
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        assert!(here.is_dir());
    }
    assert_eq!(fs::read_to_string(here.join("a")).unwrap(), "a\n");
}

#[test]
fn a_branch_from_a_stash_is_not_made_where_the_stash_would_not_fit() {
    let t = twin();
    t.write("t", "stashed\n");
    t.write("extra/new", "stashed\n");
    t.pyn_ok(&["stash", "-u"]);
    t.write("later", "later\n");
    t.pyn_ok(&["add", "later"]);
    t.pyn_ok(&["commit", "-m", "later"]);
    let refused = |undo: &str| {
        let before = (files(&t.pyn), t.pyn_ok(&["status", "--porcelain"]));
        let out = t.run_pyn(&["stash", "branch", "fresh"]);
        assert_eq!(out.status.code(), Some(1));
        assert!(text(&out.stderr).contains("nothing was changed"));
        assert_eq!(
            (files(&t.pyn), t.pyn_ok(&["status", "--porcelain"])),
            before
        );
        assert_eq!(t.pyn_ok(&["branch"]), "* main\n");
        fs::remove_file(t.pyn.join(undo)).unwrap();
    };
    t.write("extra/new", "mine\n");
    refused("extra/new");
    t.write("extra/new", "staged\n");
    t.pyn_ok(&["add", "extra/new"]);
    refused("extra/new");
    t.pyn_ok(&["rm", "--cached", "extra/new"]);
    t.each(|dir| fs::remove_dir_all(dir.join("extra")).unwrap());
    t.write("extra", "a file\n");
    refused("extra");
    t.write("t", "mine\n");
    refused("t");
    t.pyn_ok(&["checkout", "--", "t"]);
    t.pyn_ok(&["add", "t"]);
    // An edit elsewhere comes along, as with any switch.
    t.write("gone", "carried\n");
    t.pyn_ok(&["stash", "branch", "fresh"]);
    let read = |path: &str| fs::read_to_string(t.pyn.join(path)).unwrap();
    assert_eq!(
        (read("t"), read("gone")),
        ("stashed\n".into(), "carried\n".into())
    );
    assert_eq!(read("extra/new"), "stashed\n");
    assert!(!t.pyn.join("later").exists());
}

#[test]
fn a_stash_at_a_stopped_rebase_names_no_branch() {
    let t = two_branches(true);
    t.stops(&["rebase", "-x", "false", "side"]);
    t.write("gone", "edited\n");
    t.step(&["stash"]);
    same_list(&t);
    assert!(t.pyn_ok(&["stash", "list"]).contains("WIP on (no branch)"));
}

#[test]
fn a_repository_inside_this_one_is_left_alone() {
    let t = twin();
    t.each(|dir| {
        let inner = dir.join("lib/inner");
        fs::create_dir_all(&inner).unwrap();
        let mut git = std::process::Command::new(crate::gitsrv::program("git"));
        let made = git.args(["init", "-q"]).current_dir(&inner).status();
        assert!(made.unwrap().success());
    });
    t.write("lib/inner/own", "its own\n");
    t.write("lib/mine", "mine\n");
    t.step(&["stash", "-u"]);
    assert!(t.pyn.join("lib/inner/own").exists() && t.git.join("lib/inner/own").exists());
    assert!(!t.pyn.join("lib/mine").exists());
    same_list(&t);
    let shown = t.pyn_ok(&["stash", "show", "-u", "--name-only"]);
    assert_eq!(shown, t.git_ok(&["stash", "show", "-u", "--name-only"]));
    t.step(&["stash", "pop"]);
    assert_eq!(
        fs::read_to_string(t.pyn.join("lib/mine")).unwrap(),
        "mine\n"
    );
}

#[test]
fn an_edit_made_after_an_autostash_was_cut_off_is_never_replaced() {
    let t = twin();
    t.write("t", "mine\n");
    t.pyn_ok(&["stash"]);
    let id = fs::read_to_string(t.store().join("refs/stash")).unwrap();
    t.pyn_ok(&["stash", "clear"]);
    fs::write(aside(&t), id).unwrap();
    t.write("t", "newer\n");
    let out = t.run_pyn(&["rebase", "--abort"]);
    let said = text(&out.stderr);
    assert!(!out.status.success());
    assert!(
        said.contains("still put aside") && said.contains("--quit"),
        "{said}"
    );
    assert_eq!(fs::read_to_string(t.pyn.join("t")).unwrap(), "newer\n");
    t.pyn_ok(&["rebase", "--quit"]);
    assert_eq!(fs::read_to_string(t.pyn.join("t")).unwrap(), "newer\n");
    assert_eq!(t.pyn_ok(&["show", "stash@{0}:t"]), "mine\n");
}

#[test]
fn stashes_do_not_expire_with_the_reflogs() {
    let t = twin();
    t.write("t", "old\n");
    t.step(&["stash"]);
    let wait = 400 * 24 * 60 * 60;
    let log = |dir: &Path| dir.join("logs/refs/stash");
    for dir in [t.store(), t.git.join(".git")] {
        let text = fs::read_to_string(log(&dir)).unwrap();
        let time: i64 = text
            .split("> ")
            .nth(1)
            .and_then(|r| r.split(' ').next())
            .unwrap()
            .parse()
            .unwrap();
        let old = text.replace(&time.to_string(), &(time - wait).to_string());
        fs::write(log(&dir), old).unwrap();
    }
    t.step(&["reflog", "expire", "--all"]);
    t.step(&["reflog", "expire", "--expire=now", "main"]);
    same(&t);
    assert_eq!(t.pyn_ok(&["stash", "list"]).lines().count(), 1);
    t.step(&["reflog", "expire", "--expire=now", "--all"]);
    same_list(&t);
}

#[test]
fn a_mode_and_a_content_change_merge() {
    let t = twin();
    let chmod = |dir: &Path| {
        fs::set_permissions(dir.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    };
    t.each(chmod);
    t.step(&["stash"]);
    t.commit("run.sh", "#!/bin/sh\ntrue\n", "content");
    t.step(&["stash", "pop"]);
    same(&t);
    t.step(&["reset", "--hard"]);
    t.write("run.sh", "#!/bin/sh\ntrue\nfalse\n");
    t.step(&["stash"]);
    t.each(chmod);
    t.step(&["commit", "-am", "mode"]);
    t.step(&["stash", "pop"]);
    same(&t);
}

#[test]
fn a_file_becomes_a_folder_and_a_folder_a_file() {
    for untracked in [false, true] {
        let t = twin();
        t.each(|dir| {
            fs::remove_file(dir.join("gone")).unwrap();
            fs::remove_dir_all(dir.join("dir")).unwrap();
        });
        t.write("gone/in", "folder\n");
        t.write("dir", "file\n");
        let before = files(&t.pyn);
        match untracked {
            true => t.pyn_ok(&["stash", "-u"]),
            false => {
                t.pyn_ok(&["add", "-A"]);
                t.pyn_ok(&["stash"])
            }
        };
        assert_eq!(t.pyn_ok(&["status", "--porcelain"]), "");
        t.pyn_ok(&["stash", "pop"]);
        assert_eq!(files(&t.pyn), before);
        // What is staged now can be committed: no path is a file and a folder.
        t.pyn_ok(&["add", "-A"]);
        t.pyn_ok(&["commit", "-m", "swapped"]);
        let tree = t.on_store(&["ls-tree", "-r", "--name-only", "main"]);
        assert_eq!(tree, "bin\ndir\ngone/in\nrun.sh\nt\n");
    }
}

#[test]
fn a_link_in_the_place_of_a_folder_comes_back_as_a_folder() {
    let t = twin();
    t.each(|dir| std::os::unix::fs::symlink("t", dir.join("link")).unwrap());
    t.step(&["add", "link"]);
    t.step(&["commit", "-m", "link"]);
    t.each(|dir| fs::remove_file(dir.join("link")).unwrap());
    t.write("link/in", "in\n");
    t.step(&["add", "-A"]);
    t.step(&["stash"]);
    same(&t);
    t.step(&["stash", "pop"]);
    same(&t);
}

#[test]
fn nothing_to_stash_under_a_name_or_in_the_staging_area() {
    let t = twin();
    t.step(&["stash", "push", "--staged"]);
    t.step(&["stash", "-u", "--", "no-such-file"]);
    t.refuses(&["stash", "--", "no-such-file"], 1);
    t.write("t", "edited\n");
    t.refuses(&["stash", "push", "--staged"], 1);
    same(&t);
}

#[test]
fn a_link_an_autostash_cannot_merge_stays_as_in_git() {
    let t = two_branches(true);
    for (branch, to) in [("side", "side"), ("main", "main")] {
        t.step(&["switch", branch]);
        t.each(|dir| std::os::unix::fs::symlink(to, dir.join("link")).unwrap());
        t.step(&["add", "link"]);
        t.step(&["commit", "-m", "link"]);
    }
    t.step(&["switch", "side"]);
    t.each(|dir| {
        fs::remove_file(dir.join("link")).unwrap();
        std::os::unix::fs::symlink("mine", dir.join("link")).unwrap();
    });
    t.step(&["rebase", "--autostash", "--onto", "main", "side"]);
    t.same_trees();
    same_list(&t);
    assert_eq!(t.pyn_ok(&["show", "stash@{0}:link"]), "mine");
}

#[test]
fn the_staging_area_is_replaced_whole_and_never_cut_short() {
    let t = twin();
    many_changes(&t);
    let index = t.pyn.join(".pyn/local_only/state/index.toml");
    let kept = t.pyn.join(".pyn/local_only/kept.toml");
    fs::hard_link(&index, &kept).unwrap();
    let before = fs::read_to_string(&index).unwrap();
    t.pyn_ok(&["add", "bin"]);
    assert_ne!(fs::read_to_string(&index).unwrap(), before);
    assert_eq!(fs::read_to_string(&kept).unwrap(), before);
}

const MAP: &str = "Content/m.umap";
const CODE: &str = "Source/a.cpp";

struct Served {
    env: Env,
    ws: PathBuf,
}

impl Served {
    fn new(env: Env) -> Self {
        env.seed("alice", CODE, "a0\n", None);
        env.seed("alice", MAP, "map 0", None);
        let ws = env.dir("ws");
        let (source, target) = (env.source(REPO), ws.to_str().unwrap().to_string());
        env.ok(&env.dir("home"), "alice", &["clone", &source, &target]);
        Served {
            ws: pyn_git::canonicalize(&ws).unwrap(),
            env,
        }
    }

    fn ok(&self, args: &[&str]) -> String {
        self.env.ok(&self.ws, "alice", args)
    }

    fn fails(&self, args: &[&str]) -> String {
        let out = self.env.run(&self.ws, "alice", args);
        assert_eq!(
            out.status.code(),
            Some(1),
            "{args:?}: {}",
            text(&out.stderr)
        );
        text(&out.stderr)
    }

    fn write(&self, path: &str, body: &str) {
        let file = self.ws.join(path);
        if file.exists() {
            make_writable(&file);
        }
        fs::write(file, body).unwrap();
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.ws.join(path)).unwrap()
    }

    fn entries(&self) -> usize {
        self.ok(&["stash", "list"]).lines().count()
    }

    fn holds_lock(&self) -> bool {
        self.ok(&["locks"]).contains(MAP)
    }
}

#[test]
fn an_exclusive_file_is_stashed_under_its_lock_and_the_lock_stays() {
    let s = Served::new(start());
    s.ok(&["lock", MAP]);
    s.write(MAP, "map 1");
    s.write(CODE, "a1\n");
    s.ok(&["stash"]);
    assert_eq!((s.read(MAP), s.read(CODE)), ("map 0".into(), "a0\n".into()));
    assert!(s.holds_lock());
    s.write(MAP, "still writable");
    s.ok(&["checkout", "--yes", "--", MAP]);
    s.ok(&["stash", "pop"]);
    assert_eq!((s.read(MAP), s.read(CODE)), ("map 1".into(), "a1\n".into()));
    assert_eq!(s.entries(), 0);
}

#[test]
fn an_edit_without_the_lock_is_not_stashed() {
    let s = Served::new(start());
    s.write(MAP, "map 1");
    s.write(CODE, "a1\n");
    for args in [&["stash"][..], &["stash", "-k"], &["stash", "push", MAP]] {
        let err = s.fails(args);
        assert!(err.contains(MAP) && !err.contains(CODE), "{err}");
        assert_eq!((s.read(MAP), s.read(CODE)), ("map 1".into(), "a1\n".into()));
        assert_eq!(s.entries(), 0);
    }
    s.ok(&["stash", "push", CODE]);
    assert_eq!((s.read(MAP), s.read(CODE)), ("map 1".into(), "a0\n".into()));

    s.env.ok(&s.ws, "bob", &["lock", MAP]);
    assert!(s.fails(&["stash"]).contains("bob"));
    assert_eq!(s.read(MAP), "map 1");
}

#[test]
fn a_pop_is_refused_while_somebody_else_holds_the_lock() {
    let s = Served::new(start());
    s.ok(&["lock", MAP]);
    s.write(MAP, "map 1");
    s.ok(&["stash", "-k"]);
    s.ok(&["unlock", MAP]);
    s.env.ok(&s.ws, "bob", &["lock", MAP]);
    assert!(s.fails(&["stash", "pop"]).contains("bob"));
    assert_eq!((s.read(MAP), s.entries()), ("map 0".into(), 1));
}

#[test]
fn a_pop_needs_the_lock_of_an_exclusive_file() {
    let s = Served::new(start());
    s.ok(&["lock", MAP]);
    s.write(MAP, "map 1");
    s.write(CODE, "a1\n");
    s.ok(&["stash"]);
    s.ok(&["unlock", MAP]);
    for args in [
        &["stash", "pop"][..],
        &["stash", "apply"],
        &["stash", "pop", "--index"],
        &["stash", "branch", "side"],
    ] {
        let err = s.fails(args);
        assert!(err.contains(MAP), "{err}");
        assert_eq!((s.read(MAP), s.read(CODE)), ("map 0".into(), "a0\n".into()));
        assert_eq!(s.entries(), 1);
    }
    assert_eq!(s.ok(&["branch", "--show-current"]), "main\n");
    s.ok(&["lock", MAP]);
    s.ok(&["stash", "pop"]);
    assert_eq!(s.read(MAP), "map 1");
}

#[test]
fn a_lapsed_lock_counts_as_gone() {
    let clock = Arc::new(ManualClock::new(chrono::Utc::now()));
    let s = Served::new(start_with_clock(clock.clone()));
    s.ok(&["lock", MAP]);
    s.write(MAP, "map 1");
    s.ok(&["stash"]);
    clock.advance(chrono::Duration::days(30));
    assert!(s.fails(&["stash", "pop"]).contains(MAP));
    assert_eq!((s.read(MAP), s.entries()), ("map 0".into(), 1));
    s.ok(&["lock", MAP]);
    s.ok(&["stash", "pop"]);
    assert_eq!(s.read(MAP), "map 1");
}

#[test]
fn a_newer_revision_of_an_exclusive_file_is_not_replaced_by_a_stash() {
    let s = Served::new(start());
    s.ok(&["lock", MAP]);
    s.write(MAP, "stashed");
    s.ok(&["stash"]);
    s.write(MAP, "published");
    s.ok(&["add", MAP]);
    s.ok(&["commit", "-m", "newer"]);
    s.fails(&["stash", "pop"]);
    assert_eq!((s.read(MAP), s.entries()), ("published".into(), 1));
}

#[test]
fn shared_changes_are_stashed_without_asking_the_server() {
    let s = Served::new(start());
    s.write(CODE, "a1\n");
    s.env.take_requests();
    s.ok(&["stash"]);
    s.ok(&["stash", "pop"]);
    let asked = s.env.take_requests();
    assert!(
        asked
            .iter()
            .all(|r| !r.contains("/files") && !r.contains("/locks")),
        "{asked:?}"
    );
    assert_eq!(s.read(CODE), "a1\n");
}

#[test]
fn exclusive_files_stay_where_they_are_while_the_server_cannot_be_asked() {
    let s = Served::new(start());
    let offline = |args: &[&str]| {
        let vars = [("PYN_SERVER", "http://127.0.0.1:9")];
        (s.env).run_with_vars(&s.ws, "alice", args, "UTC", &vars)
    };
    s.ok(&["lock", MAP]);
    s.write(MAP, "map 1");
    let out = offline(&["stash"]);
    assert!(!out.status.success(), "{}", text(&out.stdout));
    assert_eq!((s.read(MAP), s.entries()), ("map 1".into(), 0));
    s.ok(&["stash"]);
    for args in [&["stash", "pop"][..], &["stash", "apply"]] {
        let out = offline(args);
        assert!(!out.status.success(), "{}", text(&out.stdout));
        assert_eq!((s.read(MAP), s.entries()), ("map 0".into(), 1));
    }
    s.write(CODE, "a1\n");
    for args in [&["stash"][..], &["stash", "pop"]] {
        let out = offline(args);
        assert!(out.status.success(), "{}", text(&out.stderr));
    }
    assert_eq!((s.read(CODE), s.entries()), ("a1\n".into(), 1));
}

#[test]
fn autostash_follows_the_rule_for_locks() {
    let s = Served::new(start());
    s.write(MAP, "map 1");
    let out = s.env.run(
        &s.ws,
        "alice",
        &["rebase", "--autostash", "--onto", "HEAD", "HEAD"],
    );
    assert!(!out.status.success() && text(&out.stderr).contains(MAP));
    assert_eq!((s.read(MAP), s.entries()), ("map 1".into(), 0));
}

#[test]
fn autostash_carries_changes_over_a_pull_that_merges() {
    let s = Served::new(start());
    s.write(CODE, "a0\nmine\n");
    s.ok(&["add", CODE]);
    s.ok(&["commit", "-m", "mine"]);
    s.env.seed("alice", "Source/b.cpp", "theirs\n", None);
    s.write(CODE, "edited\na0\nmine\n");
    s.write("Source/new.cpp", "new\n");
    s.ok(&["add", "Source/new.cpp"]);
    s.ok(&["pull", "--autostash"]);
    assert_eq!(s.read("Source/b.cpp"), "theirs\n");
    assert_eq!(s.read(CODE), "edited\na0\nmine\n");
    assert_eq!(s.read("Source/new.cpp"), "new\n");
    assert_eq!(s.entries(), 0);
}

#[test]
fn a_workspace_with_stashes_is_not_turned_into_a_git_repository() {
    let s = Served::new(start());
    s.write(CODE, "a1\n");
    s.ok(&["stash"]);
    let args = ["convert", "--home", "git", "--yes"];
    assert!(s.env.fails(&s.ws, "alice", &args).contains("stash"));
    s.ok(&["stash", "pop"]);
    s.ok(&args);
    assert_eq!(s.read(CODE), "a1\n");
}

#[test]
fn a_quit_that_cannot_write_the_stash_says_that_the_changes_are_still_aside() {
    let t = two_branches(true);
    t.commit("t", "M\nb\nc\nd\ne\nf\ng\nh\n", "conflict");
    edits_elsewhere(&t);
    let out = t.run_pyn(&["rebase", "--autostash", "side"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let lock = t.store().join("refs/stash.lock");
    for _ in 0..2 {
        fs::write(&lock, "").unwrap();
        let out = t.run_pyn(&["rebase", "--quit"]);
        let said = text(&out.stderr);
        assert!(!out.status.success());
        assert!(
            said.contains("stash.lock") && said.contains("still put aside"),
            "{said}"
        );
        assert!(aside(&t).exists());
    }
    fs::remove_file(&lock).unwrap();
    t.pyn_ok(&["rebase", "--quit"]);
    assert_eq!(t.pyn_ok(&["stash", "list"]), "stash@{0}: autostash\n");
}

/// Makes `t` executable in both work trees.
fn chmod(t: &Twin) {
    use std::os::unix::fs::PermissionsExt;
    t.each(|dir| {
        let mode = fs::Permissions::from_mode(0o755);
        fs::set_permissions(dir.join("t"), mode).unwrap();
    });
}

/// `main` makes `t` executable and `side` edits it, or with `swapped` the other way round.
fn mode_and_edit(swapped: bool) -> Twin {
    let t = twin();
    let edit = |t: &Twin| t.write("t", "a\nb\nc\nd\ne\nf\ng\nH\n");
    t.step(&["switch", "-c", "side"]);
    if swapped {
        chmod(&t)
    } else {
        edit(&t)
    }
    t.step(&["commit", "-am", "side"]);
    t.step(&["switch", "main"]);
    if swapped {
        edit(&t)
    } else {
        chmod(&t)
    }
    t
}

fn executable(dir: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(dir.join("t")).unwrap().permissions().mode() & 0o111 == 0o111
}

#[test]
fn a_permission_change_and_an_edit_of_one_file_merge() {
    for swapped in [false, true] {
        for command in [
            &["rebase", "--autostash", "side"][..],
            &["merge", "--autostash", "side"],
        ] {
            let t = mode_and_edit(swapped);
            t.step(command);
            same(&t);
            assert!(executable(&t.pyn), "{command:?}");
            assert_eq!(
                t.pyn_ok(&["status", "--porcelain"]),
                " M t\n",
                "{command:?}"
            );
        }
        for command in [
            &["rebase", "side"][..],
            &["merge", "--no-edit", "side"],
            &["cherry-pick", "side"],
        ] {
            let t = mode_and_edit(swapped);
            t.step(&["commit", "-am", "main"]);
            t.step(command);
            same(&t);
            assert!(executable(&t.pyn) && executable(&t.git), "{command:?}");
            let text = fs::read_to_string(t.pyn.join("t")).unwrap();
            assert!(text.ends_with("H\n"), "{command:?}");
            assert_eq!(t.pyn_ok(&["status", "--porcelain"]), "");
        }
    }
}

#[test]
fn a_conflict_in_a_file_one_side_made_executable_keeps_the_permission() {
    let t = mode_and_edit(false);
    t.step(&["commit", "-am", "mode"]);
    t.step(&["switch", "side"]);
    t.commit("t", "a\nb\nc\nd\ne\nf\ng\nside\n", "side again");
    t.step(&["switch", "main"]);
    t.commit("t", "a\nb\nc\nd\ne\nf\ng\nmain\n", "main");
    t.stops(&["merge", "side"]);
    assert!(executable(&t.pyn) && executable(&t.git));
    assert!(
        fs::read_to_string(t.pyn.join("t"))
            .unwrap()
            .contains("<<<<<<<")
    );
    t.write("t", "a\nb\nc\nd\ne\nf\ng\nboth\n");
    t.step(&["add", "t"]);
    t.step(&["commit", "-m", "merged"]);
    same(&t);
    assert!(executable(&t.pyn));
}

#[test]
fn stash_u_removes_the_empty_folders_of_what_it_puts_aside() {
    let t = Twin::sha1();
    t.write("keep", "k\n");
    assert!(t.run_pyn(&["add", "."]).status.success());
    assert!(t.run_pyn(&["commit", "-m", "base"]).status.success());
    t.write(".venv/bin/python", "p\n");
    fs::create_dir_all(t.pyn.join(".venv/lib/empty")).unwrap();
    fs::create_dir_all(t.pyn.join("elsewhere")).unwrap();
    assert!(t.run_pyn(&["stash", "-u"]).status.success());
    assert!(!t.pyn.join(".venv").exists());
    assert!(t.pyn.join("elsewhere").exists());
}
