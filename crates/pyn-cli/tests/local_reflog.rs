//! The reflogs of a pyn repository's local store: with no server they are compared with what real git writes for the
//! same steps; with one they record what fetch, pull and push do.

use crate::common;

use std::fs;
use std::path::{Path, PathBuf};

use common::twin::{Twin, text};
use common::{Env, REPO, start};

const HEAD_LOG: &str = ".pyn/local_only/store/logs/HEAD";

fn same_logs(t: &Twin) {
    let (pyn, git) = t.logs();
    for (name, log) in &git {
        assert_eq!(pyn.get(name), Some(log), "{name}");
    }
    assert_eq!(pyn.len(), git.len());
}

/// `same_logs` but for the times: a branch moves once, when a replay that stopped is done.
fn same_moves(t: &Twin) {
    let (pyn, git) = t.logs();
    let timeless = |log: &String| -> Vec<(String, String)> {
        log.lines()
            .map(|l| {
                let (ids, rest) = l.split_once(" Sol").unwrap();
                let why = rest.split_once('\t').map_or("", |(_, why)| why);
                (ids.to_string(), why.to_string())
            })
            .collect()
    };
    for (name, log) in &git {
        assert_eq!(pyn.get(name).map(timeless), Some(timeless(log)), "{name}");
    }
    assert_eq!(pyn.len(), git.len());
}

/// What both tools say a revision is; `None` when neither knows it.
fn same_rev(t: &Twin, rev: &str) -> Option<String> {
    let args = ["show", "--no-patch", "--format=%H", rev];
    let (pyn, git) = (t.run_pyn(&args), t.run_git(&args));
    assert_eq!(
        pyn.status.success(),
        git.status.success(),
        "{rev}: {}",
        text(&pyn.stderr)
    );
    // oracle-text: allowed `%H` prints an id, a machine format
    assert_eq!(text(&pyn.stdout), text(&git.stdout), "{rev}");
    git.status.success().then(|| text(&git.stdout))
}

fn three_commits() -> Twin {
    let t = Twin::new();
    for n in ["1", "2", "3"] {
        t.commit(&format!("f{n}"), n, &format!("c{n}"));
    }
    t
}

#[test]
fn every_move_is_recorded_as_git_records_it() {
    let t = three_commits();
    t.step(&["commit", "--amend", "-m", "c3b"]);
    same_logs(&t);
    for args in [
        &["branch", "b1"][..],
        &["branch", "b2", "HEAD~1"],
        &["switch", "-c", "b3"],
        &["switch", "main"],
        &["checkout", "b1"],
        &["checkout", "HEAD~1"],
        &["checkout", "main"],
        &["switch", "--detach"],
    ] {
        t.step(args);
        same_logs(&t);
    }
    t.commit("d", "d", "detached");
    t.step(&["branch", "kept"]);
    t.step(&["switch", "--detach", "main~1"]);
    t.step(&["checkout", "main"]);
    t.step(&["checkout", "main"]);
    t.step(&["switch", "-c", "feat", "HEAD~2"]);
    t.commit("x", "x", "fx");
    t.commit("y", "y", "fy");
    same_logs(&t);
    for args in [
        &["rebase", "main"][..],
        &["reset", "--hard", "HEAD~1"],
        &["reset", "--hard", "HEAD@{1}"],
        &["reset", "--soft", "HEAD~1"],
        &["reset", "--soft", "feat@{1}"],
        &["reset"],
        &["switch", "main"],
        &["merge", "feat"],
        &["switch", "-c", "f2", "HEAD~1"],
    ] {
        t.step(args);
        same_logs(&t);
    }
    t.commit("z", "z", "fz");
    for args in [
        &["merge", "main"][..],
        &["cherry-pick", "kept"],
        &["revert", "--no-edit", "HEAD"],
        &["branch", "-m", "b1", "b1x"],
        &["branch", "-m", "f3"],
        &["branch", "-D", "kept"],
        &["branch", "-M", "b1x", "b2"],
        &["switch", "-c", "ff", "b2~1"],
        &["rebase", "b2"],
        &["switch", "-c", "old", "main@{1}"],
        &["tag", "v1", "main@{2}"],
    ] {
        t.step(args);
        same_logs(&t);
    }
}

/// `mm` and `t` both change `a`; `t` has two more commits that apply anywhere.
fn diverged() -> Twin {
    let t = Twin::new();
    t.commit("a", "0\n", "base");
    t.commit("a", "1\n", "m1");
    t.commit("k", "k", "m2");
    t.step(&["branch", "mm"]);
    t.step(&["switch", "-c", "t", "HEAD~2"]);
    t.commit("a", "2\n", "t1");
    t.commit("n", "n", "t2");
    t.commit("o", "o", "t3");
    t
}

#[test]
fn a_replay_that_stops_is_recorded_as_git_records_it() {
    let t = diverged();
    t.step(&["switch", "-c", "cp", "mm"]);
    t.stops(&["cherry-pick", "t~2"]);
    t.write("a", "both\n");
    t.step(&["add", "a"]);
    t.step(&["cherry-pick", "--continue"]);
    t.step(&["cherry-pick", "t~1", "t"]);
    same_logs(&t);

    t.step(&["switch", "-c", "cp2", "mm"]);
    t.stops(&["cherry-pick", "t~1", "t~2"]);
    t.write("a", "both\n");
    t.step(&["add", "a"]);
    t.step(&["cherry-pick", "--continue"]);
    same_moves(&t);

    t.step(&["switch", "-c", "rb", "t"]);
    t.stops(&["rebase", "mm"]);
    t.write("a", "both\n");
    t.step(&["add", "a"]);
    t.step(&["rebase", "--continue"]);
    same_moves(&t);

    t.step(&["switch", "-c", "rb2", "t"]);
    t.stops(&["rebase", "mm"]);
    t.step(&["rebase", "--abort"]);
    t.step(&["switch", "-c", "rb3", "t"]);
    t.stops(&["rebase", "mm"]);
    t.step(&["rebase", "--skip"]);
    same_moves(&t);

    t.step(&["switch", "-c", "rb4", "t"]);
    *t.sheet.borrow_mut() = "sed -i -e '2s/pick/edit/' -e '3s/pick/squash/'".into();
    t.step(&["rebase", "-i", "t~3"]);
    t.commit("e", "e", "extra");
    t.step(&["rebase", "--continue"]);
    same_moves(&t);
    assert_eq!(
        same_rev(&t, "rb4@{1}"),
        same_rev(&t, "t"),
        "before the rebase"
    );

    t.step(&["switch", "-c", "mc", "mm"]);
    t.stops(&["merge", "t"]);
    t.write("a", "both\n");
    t.step(&["add", "a"]);
    t.step(&["commit", "-m", "merged"]);
    t.step(&["switch", "-c", "mc2", "mm"]);
    t.stops(&["merge", "t"]);
    t.step(&["merge", "--abort"]);
    same_moves(&t);
}

#[test]
fn a_rebase_of_a_detached_head_is_recorded() {
    let t = diverged();
    t.step(&["switch", "--detach", "t"]);
    t.stops(&["rebase", "mm"]);
    t.step(&["rebase", "--abort"]);
    same_moves(&t);
    assert_eq!(same_rev(&t, "HEAD@{0}"), same_rev(&t, "t"));
    t.step(&["switch", "--detach", "t~3"]);
    t.commit("z", "z", "alone");
    t.step(&["rebase", "mm"]);
    t.step(&["switch", "--detach", "t~3"]);
    t.step(&["rebase", "mm"]);
    same_moves(&t);
}

#[test]
fn a_cherry_pick_given_up_leaves_its_commits_in_the_log_of_head() {
    let t = diverged();
    t.step(&["switch", "-c", "cp", "mm"]);
    t.stops(&["cherry-pick", "t~1", "t~2"]);
    t.step(&["cherry-pick", "--abort"]);
    let (pyn, git) = t.logs();
    assert_eq!(pyn["HEAD"], git["HEAD"]);
    assert_eq!(same_rev(&t, "HEAD@{1}~1"), same_rev(&t, "mm"));
    same_rev(&t, "HEAD@{1}").unwrap();
}

#[test]
fn revisions_read_the_logs() {
    let t = three_commits();
    t.step(&["commit", "--amend", "-m", "c3b"]);
    t.step(&["switch", "-c", "side", "HEAD~1"]);
    t.commit("s", "s", "s1");
    for rev in [
        "HEAD@{0}",
        "HEAD@{1}",
        "HEAD@{2}",
        "HEAD@{3}~1",
        "main@{0}",
        "main@{1}",
        "main@{1}^",
        "refs/heads/main@{2}",
        "@{0}",
        "@{1}",
        "@{-1}",
    ] {
        same_rev(&t, rev).unwrap_or_else(|| panic!("{rev}"));
    }
    let range = ["log", "--format=%H", "main@{2}..main@{0}"];
    assert_eq!(t.pyn_ok(&range), t.git_ok(&range));
    for rev in ["HEAD@{99}", "main@{99}", "@{-9}", "none@{0}"] {
        assert_eq!(same_rev(&t, rev), None, "{rev}");
    }
    t.step(&["switch", "--detach", "main"]);
    same_rev(&t, "@{0}").unwrap();
    same_rev(&t, "@{1}").unwrap();

    for args in [
        &["show", "--no-patch", "main@{1}"][..],
        &["diff", "main@{1}", "main@{2}"],
        &["diff", "main@{1}"],
        &["restore", "--source", "main@{2}", "f2"],
        &["checkout", "main@{2}", "--", "f2"],
        &["log", "--ref", "main@{1}"],
    ] {
        t.pyn_ok(args);
    }
    assert_eq!(t.pyn_ok(&["show", "main@{0}:f3"]), "3");
}

#[test]
fn a_commit_that_was_reset_away_comes_back_and_survives_a_clean_up() {
    let t = three_commits();
    let lost = same_rev(&t, "HEAD").unwrap();
    t.step(&["commit", "--amend", "-m", "other"]);
    t.step(&["reset", "--hard", "HEAD~2"]);
    let keep = ["gc.reflogExpire=never", "gc.reflogExpireUnreachable=never"];
    t.on_store(&["-c", keep[0], "-c", keep[1], "gc", "-q", "--prune=now"]);
    assert_eq!(same_rev(&t, "HEAD@{2}").unwrap(), lost);
    t.step(&["reset", "--hard", "HEAD@{2}"]);
    assert_eq!(same_rev(&t, "HEAD").unwrap(), lost);
    t.same_trees();
}

#[test]
fn logs_are_shown_checked_and_pruned() {
    let t = three_commits();
    t.step(&["branch", "side", "HEAD~1"]);
    let numbers = |out: String| -> Vec<String> {
        out.lines()
            .filter_map(|l| Some(l.split_once(' ')?.1.to_string()))
            .collect()
    };
    for args in [
        &["reflog"][..],
        &["reflog", "show", "main"],
        &["reflog", "-n", "2"],
        &["reflog", "side"],
    ] {
        assert_eq!(numbers(t.pyn_ok(args)), numbers(t.git_ok(args)), "{args:?}");
    }
    assert_eq!(
        t.pyn_ok(&["reflog", "list"]).lines().collect::<Vec<_>>(),
        ["HEAD", "refs/heads/main", "refs/heads/side"]
    );
    t.step(&["reflog", "exists", "refs/heads/side"]);
    t.stops(&["reflog", "exists", "refs/heads/none"]);
    t.stops(&["reflog", "none"]);
    t.step(&["reflog", "delete", "HEAD@{1}"]);
    same_logs(&t);
    t.step(&["reflog", "delete", "--rewrite", "main@{1}"]);
    same_logs(&t);
    t.step(&["reflog", "expire", "--expire=all", "side"]);
    same_logs(&t);
    t.step(&["reflog", "expire", "--expire=all", "--all"]);
    same_logs(&t);
    t.commit("f4", "4", "c4");
    same_logs(&t);
}

#[test]
fn a_store_with_no_logs_starts_them_quietly() {
    let t = three_commits();
    fs::remove_dir_all(t.store().join("logs")).unwrap();
    fs::remove_dir_all(t.git.join(".git/logs")).unwrap();
    assert_eq!(t.pyn_ok(&["reflog"]), "");
    let out = t.run_pyn(&["status"]);
    assert!(out.status.success() && out.stderr.is_empty());
    same_rev(&t, "HEAD@{1}");
    t.commit("f4", "4", "c4");
    t.step(&["branch", "side"]);
    same_logs(&t);
    same_rev(&t, "HEAD@{1}").unwrap();
}

#[test]
fn a_write_that_was_cut_off_costs_only_its_own_line() {
    let t = three_commits();
    let path = t.pyn.join(HEAD_LOG);
    let before = t.pyn_ok(&["reflog"]).lines().count();
    let mut log = fs::read(&path).unwrap();
    log.extend_from_slice(&[b'a'; 70]);
    fs::write(&path, log).unwrap();
    assert_eq!(t.pyn_ok(&["reflog"]).lines().count(), before);
    t.write("f4", "4");
    t.pyn_ok(&["add", "f4"]);
    t.pyn_ok(&["commit", "-m", "c4"]);
    assert_eq!(t.pyn_ok(&["reflog"]).lines().count(), before + 1);
}

#[test]
fn renames_move_the_log_as_in_git() {
    let t = three_commits();
    for name in ["topic", "dir/only", "x"] {
        t.step(&["branch", name, "HEAD~1"]);
    }
    t.step(&["switch", "topic"]);
    t.commit("t", "1", "t1");
    for args in [
        // Into a folder that does not exist, and back to a name that a folder had.
        &["-m", "topic", "feature/x"][..],
        &["-m", "feature/x", "feature"],
        &["-m", "feature/deep/er"],
        // Over the only branch of a folder, and over one whose log goes with it.
        &["-M", "dir/only"],
        &["-M", "main", "x"],
    ] {
        t.step(&[&["branch"], args].concat());
        same_logs(&t);
    }
    // A rename leaves two lines in the log of `HEAD`, one of which starts at nothing.
    for n in 0..14 {
        same_rev(&t, &format!("HEAD@{{{n}}}"));
        same_rev(&t, &format!("@{{{n}}}"));
        same_rev(&t, &format!("x@{{{n}}}"));
    }
    t.stops(&["branch", "-m", "x", "dir/only"]);
    t.step(&["branch", "-D", "x"]);
    same_logs(&t);
}

#[test]
fn a_rename_that_fails_leaves_every_log() {
    let t = three_commits();
    t.step(&["branch", "topic", "HEAD~1"]);
    t.step(&["branch", "dir/only", "HEAD~2"]);
    let before = (t.logs().0, t.on_store(&["for-each-ref"]));
    let refs = t.store().join("refs").join("heads");
    // The new name cannot be written, the settings cannot, and the old name cannot go.
    for lock in [
        refs.join("dir").join("only.lock"),
        t.store().join("config.lock"),
        refs.join("topic.lock"),
    ] {
        fs::write(&lock, "").unwrap();
        for args in [["-M", "topic", "dir/only"], ["-m", "topic", "feature/x"]] {
            let out = t.run_pyn(&[&["branch"], &args[..]].concat());
            if lock.ends_with("only.lock") && args[0] == "-m" {
                assert!(out.status.success());
                t.pyn_ok(&["branch", "-m", "feature/x", "topic"]);
                continue;
            }
            assert!(!out.status.success(), "{args:?} with {}", lock.display());
            assert_eq!(t.on_store(&["for-each-ref"]), before.1);
        }
        fs::remove_file(&lock).unwrap();
    }
    let after = t.logs().0;
    assert_eq!(after.len(), before.0.len());
    assert_eq!(
        after["refs/heads/dir/only"],
        before.0["refs/heads/dir/only"]
    );
    assert_eq!(after["HEAD"], before.0["HEAD"]);
}

#[test]
fn the_log_of_head_follows_the_workspace_after_a_switch_that_was_cut_off() {
    let t = three_commits();
    t.step(&["branch", "topic", "HEAD~1"]);
    t.step(&["switch", "topic"]);
    // The workspace is on `topic`, and the store never heard of it.
    let head = t.store().join("HEAD");
    fs::write(&head, "ref: refs/heads/main\n").unwrap();
    let log = t.pyn.join(HEAD_LOG);
    let mut lines = fs::read_to_string(&log).unwrap();
    lines.truncate(lines.trim_end().rfind('\n').unwrap() + 1);
    fs::write(&log, lines).unwrap();
    t.write("f4", "4");
    t.step(&["add", "f4"]);
    let on = t.on_store(&["symbolic-ref", "HEAD"]);
    assert_eq!(on, "refs/heads/topic\n");
    t.step(&["commit", "-m", "c4"]);
    t.step(&["commit", "--amend", "-m", "c4 again"]);
    same_moves(&t);
    t.step(&["reset", "--hard", "HEAD@{1}"]);
    assert_eq!(t.pyn_ok(&["log", "-n", "1", "--format=%s"]), "c4\n");

    // The same for a detached HEAD.
    t.step(&["checkout", "main~1"]);
    fs::write(&head, "ref: refs/heads/topic\n").unwrap();
    t.pyn_ok(&["status"]);
    let moved = t.pyn_ok(&["reflog", "-n", "1"]);
    let at = t.git_ok(&["rev-parse", "HEAD"]);
    assert!(
        moved.ends_with(&format!("checkout: moving from topic to {at}")),
        "{moved}"
    );
    t.commit("d", "1", "detached");
    let heads: Vec<String> = t.pyn_ok(&["reflog"]).lines().map(str::to_string).collect();
    assert!(heads[0].ends_with("commit: detached"), "{heads:?}");
}

#[test]
fn a_switch_whose_line_cannot_be_written_is_recorded_by_the_next_command() {
    let t = three_commits();
    t.step(&["branch", "topic", "HEAD~1"]);
    let lock = t.store().join("HEAD.lock");
    fs::write(&lock, "").unwrap();
    let out = t.run_pyn(&["switch", "topic"]);
    assert!(out.status.success());
    assert!(
        text(&out.stderr).contains("HEAD.lock"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(t.pyn_ok(&["branch", "--show-current"]), "topic\n");
    t.write("f4", "4");
    t.pyn_ok(&["add", "f4"]);
    // What would be missing from the log is not done.
    let out = t.run_pyn(&["commit", "-m", "c4"]);
    assert!(!out.status.success() && !text(&out.stderr).contains("moved"));
    fs::remove_file(&lock).unwrap();
    t.pyn_ok(&["commit", "-m", "c4"]);
    let log = t.pyn_ok(&["reflog", "-n", "2"]);
    let whys: Vec<&str> = log
        .lines()
        .filter_map(|l| l.split_once("}: "))
        .map(|(_, w)| w)
        .collect();
    assert_eq!(whys, ["commit: c4", "checkout: moving from main to topic"]);
}

#[test]
fn the_branch_before_is_switched_to_and_not_only_its_commit() {
    let t = three_commits();
    t.step(&["switch", "-c", "side", "HEAD~1"]);
    t.commit("s", "1", "s1");
    for args in [
        &["checkout", "@{-1}"][..],
        &["switch", "@{-1}"],
        &["checkout", "main~1"],
        &["checkout", "@{-1}"],
        &["checkout", "@{-1}"],
        &["checkout", "HEAD"],
        &["checkout", "@{-2}"],
        &["checkout", "-b", "more", "@{-1}"],
        &["merge", "--no-edit", "@{-1}"],
        &["switch", "main"],
        &["branch", "-m", "@{-1}", "renamed"],
        &["switch", "renamed"],
        &["switch", "main"],
        &["branch", "-D", "@{-1}"],
    ] {
        t.step(args);
        same_logs(&t);
        let show = ["branch", "--show-current"];
        assert_eq!(t.pyn_ok(&show), t.git_ok(&show), "{args:?}");
    }
    assert!(!t.run_pyn(&["checkout", "@{-1}"]).status.success());
    assert!(!t.run_pyn(&["switch", "@{-30}"]).status.success());
    t.step(&["checkout", "main~1"]);
    t.step(&["switch", "main"]);
    // A commit is no branch to switch to.
    assert!(!t.run_pyn(&["switch", "@{-1}"]).status.success());
    same_logs(&t);
}

#[test]
fn the_log_is_shown_after_a_rename_that_was_cut_off() {
    let t = three_commits();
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
    let log = t.pyn_ok(&["reflog"]);
    assert!(
        log.contains("commit: c3") && log.contains("to refs/heads/main/x"),
        "{log}"
    );
    assert_eq!(t.pyn_ok(&["branch", "--show-current"]), "main/x\n");
}

#[test]
fn a_tab_in_a_name_is_kept_and_read_past() {
    let t = three_commits();
    for dir in [&t.pyn, &t.git] {
        fs::write(dir.join("f1"), "new").unwrap();
    }
    let mut pyn = t.pyn_command(&["commit", "-am", "tabbed"]);
    let out = pyn
        .env("GIT_COMMITTER_NAME", "Sol\tReyes")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let shown = t.pyn_ok(&["reflog", "-n", "1"]);
    assert!(shown.ends_with("HEAD@{0}: commit: tabbed\n"), "{shown}");
    let seen_by_git = t.on_store(&["reflog", "show", "-n", "1", "--format=%gs", "main"]);
    assert_eq!(seen_by_git, "commit: tabbed\n");
}

#[test]
fn the_settings_of_the_user_do_not_turn_the_log_off() {
    let t = Twin::new();
    let home = t.pyn.parent().unwrap().join("home");
    fs::write(
        home.join(".gitconfig"),
        "[core]\n\tlogAllRefUpdates = false\n",
    )
    .unwrap();
    t.commit("a", "1", "one");
    t.commit("a", "2", "two");
    same_logs(&t);
    assert_eq!(t.logs().0["HEAD"].lines().count(), 2);
}

#[test]
fn the_newest_entry_of_an_empty_log_is_the_tip() {
    let t = three_commits();
    for logs in [t.store().join("logs"), t.git.join(".git").join("logs")] {
        for name in ["HEAD", "refs/heads/main"] {
            fs::write(logs.join(name), "").unwrap();
        }
    }
    for rev in ["HEAD@{0}", "@{0}", "main@{0}"] {
        same_rev(&t, rev).unwrap();
    }
    assert_eq!(same_rev(&t, "HEAD@{1}"), None);
}

#[test]
fn turning_the_setting_off_keeps_no_new_logs() {
    let t = Twin::new();
    t.step(&["config", "core.logAllRefUpdates", "false"]);
    t.commit("a", "1", "one");
    same_logs(&t);
    assert_eq!(t.logs().0.len(), 0);
}

#[test]
fn commands_at_the_same_time_each_leave_their_line() {
    let t = three_commits();
    let names: Vec<String> = (0..12).map(|n| format!("b{n}")).collect();
    let mut running: Vec<_> = names
        .iter()
        .map(|n| t.pyn_command(&["branch", n, "HEAD~1"]).spawn().unwrap())
        .collect();
    assert!(running.iter_mut().all(|c| c.wait().unwrap().success()));
    for name in &names {
        assert_eq!(t.pyn_ok(&["reflog", name]).lines().count(), 1, "{name}");
    }

    let before = t.logs().0["HEAD"].lines().count();
    let mut running: Vec<_> = (0..6)
        .map(|n| {
            let message = format!("parallel {n}");
            t.pyn_command(&["commit", "--amend", "-m", &message])
                .spawn()
                .unwrap()
        })
        .collect();
    let made = running
        .iter_mut()
        .filter_map(|c| c.wait().unwrap().success().then_some(()))
        .count();
    let log = t.logs().0["HEAD"].clone();
    assert!(made > 0);
    assert_eq!(log.lines().count(), before + made);
    let ends: Vec<Vec<&str>> = log
        .lines()
        .map(|l| l.split(' ').take(2).collect())
        .collect();
    assert!(
        ends.windows(2).all(|w| w[0][1] == w[1][0]),
        "each line starts where the one before it ended"
    );
}

fn clone(env: &Env, name: &str) -> PathBuf {
    let ws = env.dir(name);
    let source = env.source(REPO);
    let target = ws.to_str().unwrap();
    env.ok(&env.dir("home"), "alice", &["clone", &source, target]);
    pyn_git::canonicalize(&ws).unwrap()
}

/// The messages of a reflog, newest first.
fn log(ws: &Path, name: &str) -> Vec<String> {
    let path = ws.join(".pyn/local_only/store/logs").join(name);
    let all = fs::read_to_string(path).unwrap_or_default();
    all.lines()
        .rev()
        .map(|l| l.split_once('\t').map_or("", |(_, m)| m).to_string())
        .collect()
}

fn commit(env: &Env, ws: &Path, path: &str, message: &str) {
    fs::create_dir_all(ws.join(path).parent().unwrap()).unwrap();
    fs::write(ws.join(path), message).unwrap();
    env.ok(ws, "alice", &["add", path]);
    env.ok(ws, "alice", &["commit", "-m", message]);
}

#[test]
fn fetch_pull_and_push_are_recorded() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "a0\n", None);
    let (one, two) = (clone(&env, "one"), clone(&env, "two"));
    let start = log(&one, "HEAD");
    assert_eq!(start.len(), 1);
    assert!(start[0].starts_with("clone: from ") && start[0].ends_with(REPO));
    assert_eq!(log(&one, "refs/heads/main"), start);

    commit(&env, &two, "Source/b.cpp", "two");
    env.ok(&two, "alice", &["push"]);
    let tracking = "refs/remotes/origin/main";
    assert_eq!(log(&two, tracking)[0], "update by push");
    env.ok(&one, "alice", &["fetch"]);
    assert_eq!(log(&one, tracking)[0], "fetch: fast-forward");
    assert_eq!(log(&one, "HEAD"), start, "a fetch does not move HEAD");
    env.ok(&one, "alice", &["pull"]);
    assert_eq!(log(&one, "HEAD")[0], "pull: Fast-forward");
    assert_eq!(log(&one, "refs/heads/main")[0], "pull: Fast-forward");

    commit(&env, &two, "Source/c.cpp", "theirs");
    env.ok(&two, "alice", &["push"]);
    commit(&env, &one, "Source/d.cpp", "mine");
    env.ok(&one, "alice", &["pull", "--rebase"]);
    let head = log(&one, "HEAD");
    assert_eq!(
        head[0],
        "pull --rebase (finish): returning to refs/heads/main"
    );
    assert_eq!(head[1], "pull --rebase (pick): mine");
    assert!(head[2].starts_with("pull --rebase (start): checkout "));
    let main = log(&one, "refs/heads/main");
    assert!(main[0].starts_with("pull --rebase (finish): refs/heads/main onto "));
    assert_eq!(main[1], "commit: mine");

    commit(&env, &two, "Source/e.cpp", "theirs again");
    env.ok(&two, "alice", &["push"]);
    env.ok(&one, "alice", &["pull"]);
    assert_eq!(
        log(&one, "HEAD")[0],
        "pull: Merge made by the 'ort' strategy."
    );
}

#[test]
fn a_dropped_commit_is_found_and_restored_in_a_workspace_of_a_server() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "a0\n", None);
    let ws = clone(&env, "ws");
    commit(&env, &ws, "Source/b.cpp", "first try");
    env.ok(&ws, "alice", &["reset", "--hard", "--yes", "HEAD~1"]);
    assert!(!ws.join("Source/b.cpp").exists());

    let shown = env.ok(&ws, "alice", &["show", "HEAD@{1}"]);
    assert!(shown.contains("first try") && shown.contains("Source/b.cpp"));
    let diff = env.ok(&ws, "alice", &["diff", "HEAD@{1}"]);
    assert!(diff.contains("Source/b.cpp"), "{diff}");
    env.ok(&ws, "alice", &["reset", "--hard", "--yes", "HEAD@{1}"]);
    assert_eq!(
        fs::read_to_string(ws.join("Source/b.cpp")).unwrap(),
        "first try"
    );

    // A commit that does not build on the published tip is still no place to reset to.
    commit(&env, &ws, "Source/c.cpp", "second");
    env.ok(&ws, "alice", &["push"]);
    env.fails(&ws, "alice", &["reset", "--hard", "--yes", "HEAD@{1}"]);
}

#[test]
fn deleting_a_remote_branch_takes_its_log() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "a0\n", None);
    let ws = clone(&env, "ws");
    env.ok(&ws, "alice", &["switch", "-c", "side"]);
    commit(&env, &ws, "Source/b.cpp", "side");
    env.ok(&ws, "alice", &["push", "-u", "origin", "side"]);
    let tracking = "refs/remotes/origin/side";
    assert_eq!(log(&ws, tracking), ["update by push"]);
    env.ok(&ws, "alice", &["push", "origin", "--delete", "side"]);
    assert!(log(&ws, tracking).is_empty());
}

#[test]
fn a_user_configuration_that_does_not_parse_stops_nothing_in_a_workspace_of_a_server() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "a0\n", None);
    let file = env.dir("home").join("broken.gitconfig");
    fs::write(&file, "[user\nname = x").unwrap();
    let vars = [("GIT_CONFIG_GLOBAL", file.to_str().unwrap())];
    let ws = env.dir("ws");
    let run = |cwd: &Path, args: &[&str]| {
        let out = env.run_with_vars(cwd, "alice", args, "UTC", &vars);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
    };
    let source = env.source(REPO);
    run(&env.dir("home"), &["clone", &source, ws.to_str().unwrap()]);
    fs::write(ws.join("Source").join("a.cpp"), "a1\n").unwrap();
    run(&ws, &["commit", "-am", "one"]);
    run(&ws, &["branch", "topic"]);
    run(&ws, &["switch", "topic"]);
    run(&ws, &["branch", "-m", "other"]);
    run(&ws, &["reflog"]);
    assert_eq!(log(&ws, "HEAD").len(), 5);
    // What is kept for how long is the user's to say, so nothing is pruned without that.
    let expire = ["reflog", "expire", "--expire=now", "--all"];
    let out = env.run_with_vars(&ws, "alice", &expire, "UTC", &vars);
    assert!(!out.status.success());
    assert_eq!(log(&ws, "HEAD").len(), 5);
}

#[test]
fn a_tag_on_a_branch_deleted_everywhere_is_still_listed() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "a0\n", None);
    let ws = clone(&env, "ws");
    env.ok(&ws, "alice", &["switch", "-c", "side"]);
    commit(&env, &ws, "Source/b.cpp", "on side");
    env.ok(&ws, "alice", &["push", "-u", "origin", "side"]);
    env.ok(&ws, "alice", &["tag", "kept"]);
    commit(&env, &ws, "Source/b.cpp", "not pushed");
    env.ok(&ws, "alice", &["tag", "own"]);
    env.ok(&ws, "alice", &["switch", "main"]);
    env.ok(&ws, "alice", &["push", "origin", "--delete", "side"]);
    env.ok(&ws, "alice", &["branch", "-D", "side"]);
    let listed = env.ok(&ws, "alice", &["log", "kept"]);
    assert!(listed.contains("on side"), "{listed}");
    let refused = env.fails(&ws, "alice", &["log", "own"]);
    assert!(refused.contains("unpublished local commit"), "{refused}");
}

#[test]
fn log_of_the_hash_of_an_unpublished_commit_says_to_push() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "a0\n", None);
    let ws = clone(&env, "ws");
    commit(&env, &ws, "Source/b.cpp", "not pushed");
    let hash = env.ok(&ws, "alice", &["show", "--no-patch", "--format=%H", "HEAD"]);
    let refused = env.fails(&ws, "alice", &["log", hash.trim()]);
    assert!(refused.contains("unpublished local commit"), "{refused}");
    assert!(!refused.contains("is not a known commit"), "{refused}");
}

#[test]
fn update_refuses_a_commit_the_server_does_not_have_before_it_touches_a_file() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "a0\n", None);
    let ws = clone(&env, "ws");
    commit(&env, &ws, "Source/a.cpp", "one");
    commit(&env, &ws, "Source/b.cpp", "two");
    env.ok(&ws, "alice", &["tag", "own"]);
    let hash = env.ok(&ws, "alice", &["show", "--no-patch", "--format=%H", "HEAD"]);
    env.ok(&ws, "alice", &["reset", "--hard", "--yes", "origin/main"]);
    let state = ws
        .join(".pyn")
        .join("local_only")
        .join("state")
        .join("files.toml");
    let before = fs::read_to_string(&state).unwrap();
    for rev in [hash.trim(), "HEAD@{1}", "own", "own~1"] {
        let out = env.run(&ws, "alice", &["update", "--revision", rev]);
        assert_eq!(out.status.code(), Some(128), "{rev}");
        assert!(text(&out.stderr).contains("nothing was changed"), "{rev}");
        let a = fs::read_to_string(ws.join("Source").join("a.cpp")).unwrap();
        assert_eq!(a, "a0\n", "{rev}");
        assert!(!ws.join("Source").join("b.cpp").exists(), "{rev}");
        assert_eq!(fs::read_to_string(&state).unwrap(), before, "{rev}");
    }
    let head = env.ok(&ws, "alice", &["log", "--commits", "--format=%H"]);
    env.ok(
        &ws,
        "alice",
        &["update", "--revision", head.lines().next().unwrap()],
    );
}
