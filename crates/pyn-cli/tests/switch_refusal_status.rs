//! The exit status of every refusal of `switch`, `checkout` and `branch` in a pyn repository. The table is what git
//! ended with on the same steps (recorded by hand with git 2.43): 1 for a refusal that protects work or names a missing
//! or busy branch, 128 for a fatal error, 129 for a usage error.

use crate::work_trees::Site;

fn code(s: &Site, at: &std::path::Path, args: &[&str]) -> i32 {
    s.run_with(at, &[], args).status.code().unwrap()
}

fn check(s: &Site, table: &[(&[&str], i32)]) {
    for (args, want) in table {
        assert_eq!(code(s, &s.main, args), *want, "pyn {args:?}");
    }
}

/// `main` has a.txt; `side` changes a.txt, adds n.txt and is not merged; `other` is checked out in a linked tree.
fn site() -> Site {
    let s = Site::new();
    s.ok(&s.main, &["switch", "-c", "side"]);
    s.commit(&s.main, "a.txt", "side\n", "side");
    s.commit(&s.main, "n.txt", "new\n", "new file");
    s.ok(&s.main, &["switch", "main"]);
    let tree = s.root.join("t");
    s.ok(
        &s.main,
        &["worktree", "add", "-b", "other", tree.to_str().unwrap()],
    );
    s
}

#[test]
fn refusals_end_with_the_status_git_gives() {
    let s = site();
    let table: &[(&[&str], i32)] = &[
        (&["switch", "nope"], 128),
        (&["switch", "-c", "side"], 128),
        (&["switch", "-c", "bad name"], 128),
        (&["switch", "--detach", "nope"], 128),
        (&["switch", "other"], 128),
        (&["checkout", "other"], 128),
        (&["checkout", "nope"], 1),
        (&["checkout", "-b", "side"], 128),
        (&["checkout", "-b", "a..b"], 128),
        (&["switch"], 128),
        (&["switch", "-c", "n1", "nope"], 128),
        (&["branch", "side"], 128),
        (&["branch", "a..b"], 128),
        (&["branch", "nb", "nope"], 128),
        (&["branch", "-d", "side"], 1),
        (&["branch", "-D", "main"], 1),
        (&["branch", "-d", "main"], 1),
        (&["branch", "-d", "nope"], 1),
        (&["branch", "-d", "other"], 1),
        (&["branch", "-m", "nope", "x"], 128),
        (&["branch", "-m", "side", "main"], 128),
        (&["branch", "-m", "a..b"], 128),
        (&["branch", "-m", "main", "a..b"], 128),
        (&["branch", "--set-upstream-to=nope"], 128),
        (&["branch", "--set-upstream-to=nope", "side"], 128),
        (&["branch", "--unset-upstream", "side"], 128),
        (&["branch", "--unset-upstream", "nope"], 128),
        (&["branch", "-d"], 128),
        (&["branch", "-a", "x"], 128),
    ];
    check(&s, table);
}

#[test]
fn a_switch_that_would_lose_work_ends_with_one() {
    let s = site();
    s.write(&s.main, "a.txt", "dirty\n");
    check(
        &s,
        &[
            (&["switch", "side"], 1),
            (&["checkout", "side"], 1),
            (&["switch", "-c", "z", "side"], 1),
            (&["checkout", "-b", "z", "side"], 1),
        ],
    );
    assert_eq!(
        std::fs::read_to_string(s.main.join("a.txt")).unwrap(),
        "dirty\n"
    );
    s.ok(&s.main, &["checkout", "--", "a.txt"]);
    s.write(&s.main, "n.txt", "mine\n");
    check(&s, &[(&["switch", "side"], 1), (&["checkout", "side"], 1)]);
    assert_eq!(
        std::fs::read_to_string(s.main.join("n.txt")).unwrap(),
        "mine\n"
    );
}

// Recorded by hand with git 2.43: each of these ends with 1 and changes nothing.
#[test]
fn an_untracked_folder_or_file_in_the_way_of_a_switch_ends_with_one() {
    let s = site();
    s.ok(&s.main, &["switch", "side"]);
    s.commit(&s.main, "e/x.txt", "x\n", "folder");
    s.ok(&s.main, &["switch", "main"]);
    s.write(&s.main, "n.txt/f", "untracked\n");
    check(&s, &[(&["switch", "side"], 1), (&["checkout", "side"], 1)]);
    assert!(s.main.join("n.txt/f").exists());
    std::fs::remove_dir_all(s.main.join("n.txt")).unwrap();
    s.write(&s.main, "e", "untracked\n");
    check(&s, &[(&["switch", "side"], 1), (&["checkout", "side"], 1)]);
    assert!(s.main.join("e").is_file());
}

#[test]
fn checkout_refusals_over_files_and_changes_end_with_one() {
    let s = site();
    check(
        &s,
        &[
            (&["checkout", "--", "nofile"], 1),
            (&["checkout", "side", "other"], 1),
            (&["branch", "-d", "-r", "nope"], 1),
        ],
    );
}

#[test]
fn checkout_dash_goes_to_the_previous_branch() {
    let s = site();
    s.ok(&s.main, &["switch", "side"]);
    s.ok(&s.main, &["switch", "main"]);
    s.ok(&s.main, &["checkout", "-"]);
    assert_eq!(s.ok(&s.main, &["branch", "--show-current"]).trim(), "side");
    s.ok(&s.main, &["checkout", "-"]);
    assert_eq!(s.ok(&s.main, &["branch", "--show-current"]).trim(), "main");
}

#[test]
fn deleting_several_branches_goes_on_after_a_missing_one_and_ends_with_one() {
    let s = site();
    assert_eq!(code(&s, &s.main, &["branch", "-D", "nope", "side"]), 1);
    let left = s.ok(&s.main, &["branch"]);
    assert!(!left.contains("side"), "{left}");
    assert!(left.contains("other"), "{left}");
}

/// The same refusals on a git repository, recorded with git 2.43 on the merge fixture: each ends with 1.
#[test]
fn a_git_repository_ends_with_one_where_git_does() {
    use crate::common::gitfix::Repo;
    let repo = Repo::merge("sha1");
    std::fs::write(repo.main.join("a.txt"), "dirty\n").unwrap();
    for args in [
        &["checkout", "-B", "z", "clean"][..],
        &["checkout", "--", "nofile"],
        &["checkout", "clean", "other"],
        &["branch", "-d", "-r", "nope"],
    ] {
        let (code, err) = repo.fails(args);
        assert_eq!(code, 1, "pyn {args:?}: {err}");
    }
    repo.ok(&["checkout", "--", "a.txt"]);
    let (code, _) = repo.fails(&["branch", "-D", "nope", "clean"]);
    assert_eq!(code, 1);
    assert!(!repo.ok(&["branch"]).contains("clean"));
    repo.ok(&["switch", "ff"]);
    repo.ok(&["checkout", "-"]);
    assert_eq!(repo.ok(&["branch", "--show-current"]).trim(), "main");
}
