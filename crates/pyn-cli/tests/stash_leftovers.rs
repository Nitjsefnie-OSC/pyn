//! Stash and merge in a repository with no server: a stash outlives its expired log, and a merge whose branch cannot be
//! moved leaves the files where the branch is.

use std::fs;

use crate::work_trees::Site;

#[test]
fn the_newest_stash_comes_back_after_its_log_is_expired() {
    let s = Site::new();
    s.write(&s.main, "a.txt", "stashed\n");
    s.ok(&s.main, &["stash"]);
    s.ok(
        &s.main,
        &["reflog", "expire", "--expire=2099-01-01", "--all"],
    );
    assert_eq!(s.ok(&s.main, &["stash", "list"]), "");
    s.ok(&s.main, &["stash", "pop"]);
    assert_eq!(
        fs::read_to_string(s.main.join("a.txt")).unwrap(),
        "stashed\n"
    );
    assert!(
        s.fails(&s.main, &["stash", "pop"])
            .contains("No stash entries found")
    );
}

#[test]
fn a_stash_with_an_expired_log_can_be_dropped_and_is_gone() {
    let s = Site::new();
    s.write(&s.main, "a.txt", "stashed\n");
    s.ok(&s.main, &["stash"]);
    s.ok(
        &s.main,
        &["reflog", "expire", "--expire=2099-01-01", "--all"],
    );
    s.ok(&s.main, &["stash", "drop"]);
    assert!(
        s.fails(&s.main, &["stash", "drop"])
            .contains("No stash entries found")
    );
}

#[test]
fn a_merge_that_cannot_move_the_branch_puts_the_files_back() {
    let s = Site::new();
    let home = s.branch(&s.main);
    s.ok(&s.main, &["branch", "other"]);
    s.ok(&s.main, &["switch", "other"]);
    s.commit(&s.main, "new.txt", "new\n", "more");
    s.ok(&s.main, &["switch", &home]);
    let lock = s
        .main
        .join(format!(".pyn/local_only/store/refs/heads/{home}.lock"));
    fs::write(&lock, "").unwrap();

    let err = s.fails(&s.main, &["merge", "other"]);
    assert!(err.contains("holds this lock"), "{err}");
    assert!(!s.main.join("new.txt").exists());
    assert_eq!(s.changed(&s.main), Vec::<String>::new());
    assert_eq!(s.subjects(&s.main, &[]), ["one"]);

    fs::remove_file(&lock).unwrap();
    s.ok(&s.main, &["merge", "other"]);
    assert!(s.main.join("new.txt").exists());
    assert_eq!(s.subjects(&s.main, &[]), ["more", "one"]);
}

/// A file name with a backslash is a name on Unix only; Windows reads it as a folder.
#[cfg(unix)]
#[test]
fn a_file_with_a_backslash_in_its_name_is_refused_and_nothing_is_committed() {
    use crate::common::{REPO, start};

    for extra in [&[][..], &["--no-local-store"][..]] {
        let env = start();
        env.seed("alice", "base.txt", "one", None);
        let ws = env.dir("ws");
        let source = env.source(REPO);
        let mut args = vec!["clone"];
        args.extend(extra);
        args.extend([source.as_str(), ws.to_str().unwrap()]);
        env.ok(&env.dir("home"), "alice", &args);
        fs::write(ws.join("a\\b.txt"), "back\n").unwrap();
        fs::write(ws.join("c.txt"), "c\n").unwrap();
        let said = env.fails(&ws, "alice", &["commit", "-u", "-m", "slashes"]);
        assert!(
            said.contains("the path has a backslash"),
            "{extra:?}: {said}"
        );
        let log = env.ok(&ws, "alice", &["log", "--format=%s"]);
        assert_eq!(log.lines().collect::<Vec<_>>(), ["seed"], "{extra:?}");
        let status = env.ok(&ws, "alice", &["status", "--porcelain"]);
        assert!(
            status.contains("c.txt") && status.starts_with("??"),
            "{extra:?}: {status}"
        );
    }
}
