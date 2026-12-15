//! `pyn worktree` in a repository with no server: linked work trees share the store and keep their own branch, files,
//! staging and merge state.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;
use tempfile::{TempDir, tempdir};

pub(crate) struct Site {
    _tmp: TempDir,
    pub(crate) root: PathBuf,
    pub(crate) main: PathBuf,
}

pub(crate) fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

impl Site {
    /// A repository with an identity and one commit holding `a.txt` and `d/b.txt`.
    pub(crate) fn new() -> Self {
        let tmp = tempdir().unwrap();
        let root = pyn_git::canonicalize(tmp.path()).unwrap();
        for dir in ["home", "cfg", "w"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let s = Site {
            main: root.join("w"),
            root,
            _tmp: tmp,
        };
        s.ok(&s.main, &["init"]);
        s.ok(&s.main, &["config", "user.name", "Sol Reyes"]);
        s.ok(&s.main, &["config", "user.email", "sol@example.com"]);
        s.write(&s.main, "a.txt", "one\n");
        s.write(&s.main, "d/b.txt", "bee\n");
        s.ok(&s.main, &["add", "."]);
        s.ok(&s.main, &["commit", "-m", "one"]);
        s
    }

    pub(crate) fn run_with(&self, at: &Path, vars: &[(&str, &str)], args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_pyn"));
        cmd.args(args)
            .current_dir(at)
            .env_clear()
            .env("HOME", self.root.join("home"))
            .env("USERPROFILE", self.root.join("home"))
            .env("PYN_CONFIG_DIR", self.root.join("cfg"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("TZ", "UTC")
            .stdin(Stdio::null());
        for name in ["PATH", "SYSTEMROOT"] {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        cmd.envs(vars.iter().copied()).output().unwrap()
    }

    pub(crate) fn ok(&self, at: &Path, args: &[&str]) -> String {
        let out = self.run_with(at, &[], args);
        assert!(
            out.status.success(),
            "{args:?}: {}{}",
            text(&out.stdout),
            text(&out.stderr)
        );
        text(&out.stdout)
    }

    /// Standard output and error of a command that must succeed.
    pub(crate) fn all(&self, at: &Path, args: &[&str]) -> String {
        let out = self.run_with(at, &[], args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout) + &text(&out.stderr)
    }

    /// The error text of a command that must fail.
    pub(crate) fn fails(&self, at: &Path, args: &[&str]) -> String {
        let out = self.run_with(at, &[], args);
        assert!(!out.status.success(), "{args:?}: {}", text(&out.stdout));
        text(&out.stderr)
    }

    pub(crate) fn write(&self, at: &Path, path: &str, content: &str) {
        let file = at.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, content).unwrap();
    }

    pub(crate) fn commit(&self, at: &Path, path: &str, content: &str, message: &str) {
        self.write(at, path, content);
        self.ok(at, &["add", path]);
        self.ok(at, &["commit", "-m", message]);
    }

    pub(crate) fn branch(&self, at: &Path) -> String {
        self.ok(at, &["branch", "--show-current"])
            .trim()
            .to_string()
    }

    pub(crate) fn head(&self, at: &Path) -> String {
        let status: Value = serde_json::from_str(&self.ok(at, &["--json", "status"])).unwrap();
        status["head"].as_str().unwrap().to_string()
    }

    /// The paths `status` lists.
    pub(crate) fn changed(&self, at: &Path) -> Vec<String> {
        let status: Value = serde_json::from_str(&self.ok(at, &["--json", "status"])).unwrap();
        let files = status["files"].as_array().unwrap();
        files
            .iter()
            .map(|f| f["path"].as_str().unwrap().to_string())
            .collect()
    }

    pub(crate) fn subjects(&self, at: &Path, what: &[&str]) -> Vec<String> {
        let mut args = vec!["log", "--format=%s"];
        args.extend(what);
        self.ok(at, &args).lines().map(str::to_string).collect()
    }

    /// A linked work tree `name` beside the main one, on a new branch of the same name.
    pub(crate) fn link(&self, name: &str) -> PathBuf {
        self.ok(&self.main, &["worktree", "add", &format!("../{name}")]);
        self.root.join(name)
    }

    pub(crate) fn registry(&self) -> PathBuf {
        self.main.join(".pyn/local_only/store/worktrees")
    }
}

fn nothing_changed(s: &Site, at: &Path) {
    assert_eq!(s.changed(at), Vec::<String>::new());
}

#[test]
fn a_linked_work_tree_has_the_files_and_its_own_branch() {
    let s = Site::new();
    let l = s.link("l");
    assert_eq!(fs::read_to_string(l.join("a.txt")).unwrap(), "one\n");
    assert_eq!(fs::read_to_string(l.join("d/b.txt")).unwrap(), "bee\n");
    assert_eq!(s.branch(&l), "l");
    assert_eq!(s.branch(&s.main), "main");
    assert_eq!(s.head(&l), s.head(&s.main));
    let list = s.ok(&s.main, &["worktree", "list"]);
    let lines: Vec<&str> = list.lines().collect();
    assert_eq!(lines.len(), 2, "{list}");
    assert!(lines[0].contains("[main]") && lines[0].contains(s.main.to_str().unwrap()));
    assert!(lines[1].contains("[l]") && lines[1].contains(l.to_str().unwrap()));
    let pointer = fs::read_to_string(l.join(".pyn/local_only/worktree")).unwrap();
    let pointer = pointer.replace('\\', "/");
    assert!(pointer.starts_with("gitdir: ") && pointer.contains("store/worktrees/l"));
    assert!(s.registry().join("l/commondir").is_file());
    assert!(s.registry().join("l/HEAD").is_file());
    // Nothing of the store is copied.
    assert!(!l.join(".pyn/local_only/store").exists());
    // The same list from the linked tree.
    assert_eq!(s.ok(&l, &["worktree", "list"]), list);
}

#[test]
fn files_and_get_commit_work_in_a_linked_work_tree() {
    let s = Site::new();
    let l = s.link("l");
    let listing: Value = serde_json::from_str(&s.ok(&l, &["--json", "files"])).unwrap();
    let paths: Vec<&str> = listing["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap())
        .collect();
    assert!(
        paths.contains(&"a.txt") && paths.contains(&"d/b.txt"),
        "{paths:?}"
    );
    assert_eq!(s.ok(&l, &["get", "a.txt", "--commit", "HEAD"]), "one\n");
}

#[test]
fn a_commit_in_one_tree_is_there_for_the_other_at_once() {
    let s = Site::new();
    let l = s.link("l");
    s.commit(&l, "c.txt", "see\n", "from l");
    assert_eq!(s.subjects(&s.main, &["l"]), ["from l", "one"]);
    assert_eq!(s.subjects(&s.main, &[]), ["one"]);
    s.ok(&s.main, &["merge", "l"]);
    assert_eq!(fs::read_to_string(s.main.join("c.txt")).unwrap(), "see\n");
    assert_eq!(s.head(&s.main), s.head(&l));
    // And the other way round.
    s.commit(&s.main, "e.txt", "eh\n", "from main");
    s.ok(&l, &["merge", "main"]);
    assert!(l.join("e.txt").exists());
    assert_eq!(s.changed(&l), Vec::<String>::new());
}

#[test]
fn staging_and_merge_state_belong_to_one_tree() {
    let s = Site::new();
    let l = s.link("l");
    s.write(&l, "a.txt", "changed in l\n");
    s.ok(&l, &["add", "a.txt"]);
    assert_eq!(s.changed(&l), ["a.txt"]);
    nothing_changed(&s, &s.main);
    assert_eq!(fs::read_to_string(s.main.join("a.txt")).unwrap(), "one\n");

    s.ok(&l, &["commit", "-m", "l edit"]);
    s.commit(&s.main, "a.txt", "changed in main\n", "main edit");
    let out = s.run_with(&l, &[], &["merge", "main"]);
    assert!(!out.status.success(), "a conflict stops the merge");
    assert!(l.join(".pyn/local_only/state/merge.toml").exists());
    assert!(!s.main.join(".pyn/local_only/state/merge.toml").exists());
    // The main tree commits and switches while the other has a merge going.
    s.commit(&s.main, "x.txt", "x\n", "unrelated");
    assert_eq!(s.branch(&s.main), "main");
    s.ok(&l, &["merge", "--abort"]);
    assert_eq!(
        fs::read_to_string(l.join("a.txt")).unwrap(),
        "changed in l\n"
    );
}

#[test]
fn stashes_are_shared_and_the_rest_of_the_state_is_not() {
    let s = Site::new();
    let l = s.link("l");
    s.write(&l, "a.txt", "stashed\n");
    s.ok(&l, &["stash"]);
    assert_eq!(fs::read_to_string(l.join("a.txt")).unwrap(), "one\n");
    assert!(s.ok(&s.main, &["stash", "list"]).contains("stash@{0}"));
    s.ok(&s.main, &["stash", "pop"]);
    assert_eq!(
        fs::read_to_string(s.main.join("a.txt")).unwrap(),
        "stashed\n"
    );
    assert_eq!(s.ok(&l, &["stash", "list"]), "");
}

#[test]
fn a_branch_that_another_tree_has_is_not_moved_or_deleted() {
    let s = Site::new();
    let l = s.link("l");
    s.commit(&l, "c.txt", "c\n", "on l");
    let tip = s.head(&l);
    for args in [
        &["switch", "l"][..],
        &["checkout", "l"],
        &["branch", "-d", "l"],
        &["branch", "-D", "l"],
    ] {
        let err = s.fails(&s.main, args);
        assert!(
            err.contains("worktree at") && err.contains('l'),
            "{args:?}: {err}"
        );
    }
    // A forced rename over it, and a rebase of it, are refused too; renaming it is not, see below.
    s.ok(&s.main, &["branch", "other"]);
    let err = s.fails(&s.main, &["branch", "-M", "other", "l"]);
    assert!(err.contains("worktree at"), "{err}");
    let err = s.fails(&s.main, &["rebase", "main", "l"]);
    assert!(err.contains("worktree at"), "{err}");
    assert_eq!(s.branch(&s.main), "main");
    assert_eq!(s.head(&l), tip);
    assert_eq!(s.branch(&l), "l");
    assert_eq!(fs::read_to_string(l.join("c.txt")).unwrap(), "c\n");
    assert!(!s.main.join("c.txt").exists());
    // The tree itself may leave it, and then another may take it.
    s.ok(&l, &["switch", "-c", "free"]);
    s.ok(&s.main, &["switch", "l"]);
    assert_eq!(s.branch(&s.main), "l");
    assert!(s.fails(&l, &["switch", "l"]).contains("worktree at"));
}

#[test]
fn a_tree_cannot_start_on_a_branch_another_has_unless_forced() {
    let s = Site::new();
    let _l = s.link("l");
    let err = s.fails(&s.main, &["worktree", "add", "../m", "l"]);
    assert!(err.contains("already used by worktree"), "{err}");
    let err = s.fails(&s.main, &["worktree", "add", "../m2", "main"]);
    assert!(err.contains("already used by worktree"), "{err}");
    assert!(!s.root.join("m").exists() && !s.root.join("m2").exists());
    s.ok(&s.main, &["worktree", "add", "-f", "../m", "l"]);
    assert_eq!(s.branch(&s.root.join("m")), "l");
}

#[test]
fn any_number_of_trees_can_be_detached_at_different_commits() {
    let s = Site::new();
    let first = s.head(&s.main);
    s.commit(&s.main, "b.txt", "b\n", "two");
    let second = s.head(&s.main);
    let l = s.link("l");
    s.ok(&l, &["switch", "--detach", &first]);
    s.ok(&s.main, &["switch", "--detach", "HEAD"]);
    s.ok(&s.main, &["worktree", "add", "--detach", "../m", &first]);
    s.ok(&s.main, &["worktree", "add", "--detach", "../n"]);
    let (m, n) = (s.root.join("m"), s.root.join("n"));
    let list = s.ok(&s.main, &["worktree", "list"]);
    assert_eq!(list.matches("(detached HEAD)").count(), 4, "{list}");
    let heads = [&s.main, &l, &m, &n].map(|t| s.head(t));
    assert_eq!(
        heads,
        [second.clone(), first.clone(), first.clone(), second]
    );

    // Each keeps its own commits and its own files.
    s.commit(&l, "c.txt", "c\n", "on l");
    s.commit(&m, "d.txt", "d\n", "on m");
    assert_eq!(s.subjects(&l, &[]), ["on l", "one"]);
    assert_eq!(s.subjects(&m, &[]), ["on m", "one"]);
    assert_eq!(s.subjects(&n, &[]), ["two", "one"]);
    assert!(!n.join("c.txt").exists() && !m.join("c.txt").exists());
    // The main workspace keeps its detached `HEAD` where it always was; the linked ones have theirs apart.
    let own = s.registry().join("l/refs/heads/HEAD");
    assert!(
        s.main
            .join(".pyn/local_only/store/refs/heads/HEAD")
            .is_file()
    );
    assert!(own.is_file() && s.registry().join("m/refs/heads/HEAD").is_file());
    assert_eq!(s.head(&s.main), s.head(&n));
    s.ok(&l, &["switch", "main"]);
    assert!(!own.exists());
    assert_eq!(s.branch(&l), "main");
    assert_eq!(s.subjects(&m, &[]), ["on m", "one"]);
}

#[test]
fn blame_reads_the_commit_each_tree_is_on() {
    let s = Site::new();
    s.write(&s.main, "a.txt", "one\ntwo\n");
    s.ok(&s.main, &["commit", "-am", "two"]);
    s.ok(
        &s.main,
        &["worktree", "add", "--detach", "../old", "HEAD~1"],
    );
    s.ok(&s.main, &["worktree", "add", "-b", "side", "../side"]);
    s.ok(&s.main, &["switch", "--detach", "HEAD"]);
    let (old, side) = (s.root.join("old"), s.root.join("side"));
    s.write(&side, "a.txt", "one\ntwo\nside\n");
    s.ok(&side, &["commit", "-am", "side"]);
    for (tree, lines) in [(&s.main, 2), (&old, 1), (&side, 3)] {
        let shown = s.ok(tree, &["blame", "a.txt"]);
        assert_eq!(shown.lines().count(), lines, "{shown}");
        assert!(!shown.contains("Not Committed Yet"), "{shown}");
        assert_eq!(shown, s.ok(tree, &["blame", "HEAD", "--", "a.txt"]));
    }
}

#[test]
fn a_rebase_in_one_tree_leaves_the_detached_trees_alone() {
    let s = Site::new();
    let l = s.link("l");
    s.commit(&l, "a.txt", "l side\n", "l edit");
    s.commit(&s.main, "a.txt", "main side\n", "main edit");
    s.ok(&s.main, &["worktree", "add", "--detach", "../d", "main"]);
    let d = s.root.join("d");
    let (main_head, d_head) = (s.head(&s.main), s.head(&d));
    let out = s.run_with(&l, &[], &["rebase", "main"]);
    assert!(!out.status.success(), "a conflict stops the rebase");
    assert_eq!(s.head(&s.main), main_head);
    assert_eq!(s.branch(&s.main), "main");
    assert_eq!(s.head(&d), d_head);
    assert_eq!(s.subjects(&d, &[]), ["main edit", "one"]);
    // Another tree starts its own rebase meanwhile and ends it.
    s.ok(&d, &["switch", "-c", "dd"]);
    s.commit(&d, "e.txt", "e\n", "on dd");
    s.ok(&d, &["rebase", "main"]);
    s.ok(&l, &["rebase", "--abort"]);
    assert_eq!(s.branch(&l), "l");
    assert_eq!(s.subjects(&l, &[]), ["l edit", "one"]);
}

#[test]
fn renaming_a_branch_another_tree_has_moves_that_tree_along() {
    let s = Site::new();
    let l = s.link("l");
    s.commit(&l, "c.txt", "c\n", "on l");
    let tip = s.head(&l);
    s.ok(&s.main, &["branch", "-m", "l", "z"]);
    assert_eq!(s.branch(&l), "z");
    assert_eq!(s.head(&l), tip);
    assert_eq!(
        fs::read_to_string(s.registry().join("l/HEAD")).unwrap(),
        "ref: refs/heads/z\n"
    );
    assert_eq!(
        fs::read_to_string(l.join(".pyn/local_only/state/branch"))
            .unwrap()
            .trim(),
        "z"
    );
    let list = s.ok(&s.main, &["worktree", "list"]);
    assert!(list.contains("[z]") && !list.contains("[l]"), "{list}");
    // The tree's own log has the rename, as in git, and its commits go on the renamed branch.
    let log = s.ok(&l, &["reflog"]);
    assert!(
        log.contains("renamed refs/heads/l to refs/heads/z"),
        "{log}"
    );
    s.commit(&l, "d.txt", "d\n", "after");
    assert_eq!(s.subjects(&s.main, &["z"]), ["after", "on l", "one"]);
    assert!(!s.ok(&s.main, &["branch"]).contains("  l\n"));
    // From the linked tree, the main one follows too.
    s.ok(&l, &["branch", "-m", "main", "top"]);
    assert_eq!(s.branch(&s.main), "top");
    assert_eq!(s.branch(&l), "z");
}

#[test]
fn a_branch_rebased_elsewhere_is_not_renamed_but_one_with_a_merge_is() {
    let s = Site::new();
    let l = s.link("l");
    s.commit(&l, "a.txt", "l side\n", "l edit");
    s.commit(&s.main, "a.txt", "main side\n", "main edit");
    let out = s.run_with(&l, &[], &["rebase", "main"]);
    assert!(!out.status.success());
    let err = s.fails(&s.main, &["branch", "-m", "l", "z"]);
    assert!(err.contains("rebased") && err.contains('l'), "{err}");
    s.ok(&l, &["rebase", "--abort"]);
    assert_eq!(s.branch(&l), "l");
    let out = s.run_with(&l, &[], &["merge", "main"]);
    assert!(!out.status.success());
    s.ok(&s.main, &["branch", "-m", "l", "z"]);
    assert_eq!(s.branch(&l), "z");
    s.write(&l, "a.txt", "both\n");
    s.ok(&l, &["add", "a.txt"]);
    s.ok(&l, &["commit", "-m", "merged"]);
    assert_eq!(s.subjects(&s.main, &["z"])[0], "merged");
    assert!(s.ok(&s.main, &["branch"]).contains("z"));
}

#[test]
fn a_branch_is_not_renamed_under_a_tree_that_is_running_a_command() {
    let s = Site::new();
    let l = s.link("l");
    let running = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(l.join(".pyn/local_only/state/workspace.lock"))
        .unwrap();
    running.lock().unwrap();
    let err = s.fails(&s.main, &["branch", "-m", "l", "z"]);
    assert!(err.contains("busy") || err.contains("changing"), "{err}");
    assert_eq!(s.branch(&l), "l");
    assert!(s.ok(&s.main, &["branch"]).contains("  l\n"));
    drop(running);
    s.ok(&s.main, &["branch", "-m", "l", "z"]);
    assert_eq!(s.branch(&l), "z");
}

#[test]
fn a_new_tree_starts_its_log_as_git_does_and_reads_only_its_own() {
    let s = Site::new();
    s.commit(&s.main, "b.txt", "b\n", "two");
    let main_log = s.ok(&s.main, &["reflog"]);
    let l = s.link("l");
    let d = s.root.join("d");
    s.ok(&s.main, &["worktree", "add", "--detach", "../d", "HEAD~1"]);
    let log = s.ok(&l, &["reflog"]);
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 2, "{log}");
    assert!(
        lines[0].contains("HEAD@{0}: reset: moving to HEAD"),
        "{log}"
    );
    assert!(lines[1].ends_with("HEAD@{1}: "), "{log}");
    assert_eq!(s.ok(&d, &["reflog"]).lines().count(), 1);
    assert_eq!(s.ok(&s.main, &["reflog"]), main_log);
    assert_eq!(s.subjects(&l, &["-n1", "HEAD@{1}"]), ["two"]);
    assert_eq!(s.subjects(&d, &["-n1", "HEAD@{0}"]), ["one"]);

    s.commit(&l, "c.txt", "c\n", "on l");
    s.commit(&d, "e.txt", "e\n", "on d");
    let log = s.ok(&l, &["reflog"]);
    assert!(
        log.contains("HEAD@{0}: commit: on l") && !log.contains("on d"),
        "{log}"
    );
    assert_eq!(s.subjects(&l, &["-n1", "HEAD@{1}"]), ["two"]);
    assert_eq!(s.subjects(&d, &["-n1", "HEAD@{1}"]), ["one"]);
    assert_eq!(s.ok(&s.main, &["reflog"]), main_log);
    s.ok(&l, &["switch", "-c", "x"]);
    assert!(
        s.ok(&l, &["reflog"])
            .contains("checkout: moving from l to x")
    );
    assert!(!s.ok(&s.main, &["reflog"]).contains("moving from l"));
}

/// The lock files that a finished command must not leave in the store or the registry.
fn left_locks(s: &Site) -> Vec<String> {
    let mut found = Vec::new();
    let mut folders = vec![s.main.join(".pyn/local_only/store")];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap().flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if path.is_dir() {
                folders.push(path);
            } else if name.ends_with(".lock") && name != "renaming.lock" || name.ends_with(".held")
            {
                found.push(path.display().to_string());
            }
        }
    }
    found
}

#[test]
fn commands_in_two_trees_at_once_lose_nothing_and_leave_no_lock_file() {
    let s = Site::new();
    let l = s.link("l");
    let trees = [s.main.clone(), l.clone()];
    std::thread::scope(|scope| {
        for (n, tree) in trees.iter().enumerate() {
            let s = &s;
            scope.spawn(move || {
                for i in 0..6 {
                    let file = format!("t{n}_{i}.txt");
                    s.commit(tree, &file, "x\n", &format!("t{n} {i}"));
                    s.ok(tree, &["branch", &format!("b{n}_{i}")]);
                    s.write(tree, "a.txt", &format!("stash {n} {i}\n"));
                    s.ok(tree, &["stash"]);
                }
            });
        }
    });
    for (n, tree) in trees.iter().enumerate() {
        let subjects = s.subjects(tree, &[]);
        assert_eq!(subjects.len(), 7, "{subjects:?}");
        assert_eq!(subjects[0], format!("t{n} 5"));
    }
    let branches = s.ok(&s.main, &["branch"]);
    for n in 0..2 {
        for i in 0..6 {
            assert!(branches.contains(&format!("b{n}_{i}")), "{branches}");
        }
    }
    let stashes = s.ok(&s.main, &["stash", "list"]);
    assert_eq!(stashes.lines().count(), 12, "{stashes}");
    assert_eq!(left_locks(&s), Vec::<String>::new());
    nothing_changed(&s, &s.main);
    nothing_changed(&s, &l);
}

#[test]
fn a_branch_made_in_both_trees_at_once_is_made_once() {
    let s = Site::new();
    let l = s.link("l");
    let trees = [s.main.clone(), l.clone()];
    let made: Vec<Vec<bool>> = std::thread::scope(|scope| {
        let runs: Vec<_> = trees
            .iter()
            .map(|tree| {
                let s = &s;
                scope.spawn(move || {
                    (0..8)
                        .map(|i| {
                            let name = format!("same{i}");
                            s.run_with(tree, &[], &["branch", &name]).status.success()
                        })
                        .collect::<Vec<bool>>()
                })
            })
            .collect();
        runs.into_iter().map(|r| r.join().unwrap()).collect()
    });
    for i in 0..8 {
        assert!(made[0][i] != made[1][i], "same{i} was made by {made:?}");
    }
    let branches = s.ok(&s.main, &["branch"]);
    assert_eq!(branches.matches("same").count(), 8, "{branches}");
    assert_eq!(left_locks(&s), Vec::<String>::new());
}

#[test]
fn a_merge_or_rebase_stopped_in_one_tree_does_not_hold_up_the_other() {
    let s = Site::new();
    let l = s.link("l");
    s.commit(&l, "a.txt", "l side\n", "l edit");
    s.commit(&s.main, "a.txt", "main side\n", "main edit");
    let out = s.run_with(&l, &[], &["rebase", "main"]);
    assert!(!out.status.success());
    for i in 0..3 {
        s.commit(&s.main, &format!("m{i}.txt"), "m\n", &format!("main {i}"));
    }
    s.ok(&s.main, &["branch", "extra"]);
    s.ok(&s.main, &["switch", "extra"]);
    s.ok(&s.main, &["switch", "main"]);
    s.ok(&l, &["rebase", "--abort"]);
    assert_eq!(s.branch(&l), "l");
    let out = s.run_with(&l, &[], &["merge", "main"]);
    assert!(!out.status.success());
    s.commit(&s.main, "later.txt", "x\n", "while merging");
    s.ok(&l, &["merge", "--abort"]);
    assert_eq!(s.subjects(&s.main, &[])[0], "while merging");
    assert_eq!(s.subjects(&l, &[]), ["l edit", "one"]);
    assert_eq!(left_locks(&s), Vec::<String>::new());
}

#[test]
fn add_takes_a_branch_a_new_branch_or_a_reset_one() {
    let s = Site::new();
    s.ok(&s.main, &["branch", "topic"]);
    let t = s.root.join("t");
    s.ok(&s.main, &["worktree", "add", t.to_str().unwrap(), "topic"]);
    assert_eq!(s.branch(&t), "topic");
    let n = s.root.join("n");
    let said = s.all(
        &s.main,
        &["worktree", "add", "-b", "fresh", n.to_str().unwrap()],
    );
    assert!(
        said.contains("new branch 'fresh'") && said.contains("HEAD is now at"),
        "{said}"
    );
    assert_eq!(s.branch(&n), "fresh");
    s.commit(&s.main, "m.txt", "m\n", "two");
    let r = s.root.join("r");
    let err = s.fails(
        &s.main,
        &["worktree", "add", "-b", "fresh", r.to_str().unwrap()],
    );
    assert!(err.contains("already exists"), "{err}");
    let err = s.fails(
        &s.main,
        &["worktree", "add", "-B", "fresh", r.to_str().unwrap()],
    );
    assert!(err.contains("already used"), "{err}");
    s.ok(&s.main, &["worktree", "remove", n.to_str().unwrap()]);
    s.ok(
        &s.main,
        &["worktree", "add", "-B", "fresh", r.to_str().unwrap()],
    );
    assert_eq!(s.head(&r), s.head(&s.main), "the branch was reset to HEAD");
    assert!(r.join("m.txt").exists());
    let err = s.fails(&s.main, &["worktree", "add", "../zz", "nosuch..ref"]);
    assert!(err.contains("invalid reference"), "{err}");
}

#[test]
fn no_checkout_leaves_the_files_out_and_orphan_starts_empty() {
    let s = Site::new();
    let p = s.root.join("p");
    s.ok(
        &s.main,
        &["worktree", "add", "--no-checkout", p.to_str().unwrap()],
    );
    assert!(!p.join("a.txt").exists());
    assert_eq!(
        s.changed(&p),
        [".pyn/pyn.toml", "a.txt", "d/b.txt"],
        "deleted, as in git"
    );
    s.ok(&p, &["restore", "--yes", "."]);
    assert_eq!(fs::read_to_string(p.join("a.txt")).unwrap(), "one\n");

    let o = s.root.join("o");
    s.ok(
        &s.main,
        &["worktree", "add", "--orphan", o.to_str().unwrap()],
    );
    assert_eq!(s.branch(&o), "o");
    assert!(!o.join("a.txt").exists());
    s.commit(&o, "only.txt", "mine\n", "root");
    assert_eq!(s.subjects(&s.main, &["o"]), ["root"]);
}

#[test]
fn add_refuses_what_it_cannot_do_and_leaves_nothing() {
    let s = Site::new();
    let full = s.root.join("full");
    s.write(&full, "x", "y");
    let err = s.fails(&s.main, &["worktree", "add", full.to_str().unwrap()]);
    assert!(err.contains("already exists"), "{err}");
    assert!(!s.registry().exists());

    // A link in the way is never followed, even to an empty folder.
    #[cfg(unix)]
    {
        let target = s.root.join("target");
        fs::create_dir_all(&target).unwrap();
        let link = s.root.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let err = s.fails(&s.main, &["worktree", "add", link.to_str().unwrap()]);
        assert!(err.contains("symbolic link"), "{err}");
        assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
        assert!(!s.registry().exists());
    }

    // A failure half way takes back the folder, the registry entry and the branch.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let shut = s.root.join("shut");
        fs::create_dir_all(&shut).unwrap();
        fs::set_permissions(&shut, fs::Permissions::from_mode(0o555)).unwrap();
        let denied = fs::create_dir(shut.join("probe")).is_err();
        if denied {
            let inside = shut.join("t");
            let err = s.fails(
                &s.main,
                &["worktree", "add", "-b", "gone", inside.to_str().unwrap()],
            );
            assert!(!err.is_empty());
            assert!(!s.registry().exists(), "no registry entry is left");
            assert!(s.ok(&s.main, &["branch"]).trim() == "* main");
        }
        fs::set_permissions(&shut, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn a_linked_tree_inside_the_main_one_is_not_content_of_it() {
    let s = Site::new();
    s.ok(&s.main, &["worktree", "add", "inner"]);
    assert!(s.main.join("inner/a.txt").exists());
    nothing_changed(&s, &s.main);
    s.write(&s.main, "new.txt", "n\n");
    let err = s.fails(&s.main, &["add", "inner/a.txt"]);
    assert!(err.contains("another work tree"), "{err}");
    s.ok(&s.main, &["add", "."]);
    let staged = s.ok(&s.main, &["status", "--short"]);
    assert!(!staged.contains("inner"), "{staged}");
    s.ok(&s.main, &["commit", "-m", "two"]);
    let tree = s.ok(&s.main, &["show", "--name-only", "HEAD"]);
    assert!(!tree.contains("inner"), "{tree}");
    assert!(s.ok(&s.main, &["worktree", "list"]).lines().count() == 2);
}

#[test]
fn commands_run_in_a_subfolder_and_by_pyn_dir() {
    let s = Site::new();
    let l = s.link("l");
    let sub = l.join("d");
    s.write(&l, "d/b.txt", "edited\n");
    assert_eq!(s.changed(&sub), ["d/b.txt"]);
    s.ok(&sub, &["add", "b.txt"]);
    s.ok(&sub, &["commit", "-m", "from a subfolder"]);
    assert_eq!(s.subjects(&s.main, &["l"])[0], "from a subfolder");
    let elsewhere = s.root.join("home");
    let dir = l.join(".pyn");
    let out = s.run_with(
        &elsewhere,
        &[("PYN_DIR", dir.to_str().unwrap())],
        &["branch", "--show-current"],
    );
    assert_eq!(text(&out.stdout).trim(), "l", "{}", text(&out.stderr));
}

#[test]
fn ignore_rules_come_from_the_checkout_and_the_personal_file_is_shared() {
    let s = Site::new();
    s.commit(&s.main, ".pyn/ignore", "*.log\n", "ignore logs");
    s.write(&s.main, ".pyn/local_only/ignore", "*.tmp\n");
    let l = s.link("l");
    assert!(l.join(".pyn/ignore").is_file(), "from the checkout");
    s.write(&l, "x.log", "l\n");
    s.write(&l, "x.tmp", "t\n");
    s.write(&l, "x.txt", "keep\n");
    assert_eq!(s.changed(&l), ["x.txt"]);
}

#[test]
fn the_record_of_files_of_a_linked_tree_is_rebuilt_from_the_last_commit() {
    let s = Site::new();
    let l = s.link("l");
    s.commit(&l, "c.txt", "c\n", "on l");
    fs::remove_file(l.join(".pyn/local_only/state/files.toml")).unwrap();
    s.write(&l, "a.txt", "edited\n");
    let said = s.all(&l, &["status"]);
    assert!(said.contains("rebuilt from the last commit"), "{said}");
    assert!(l.join(".pyn/local_only/state/files.toml").is_file());
    assert_eq!(s.changed(&l), ["a.txt"]);
}

#[test]
fn lock_unlock_move_prune_and_remove_work_on_the_registry() {
    let s = Site::new();
    let l = s.link("l");
    s.ok(
        &s.main,
        &[
            "worktree",
            "lock",
            "--reason",
            "on a stick",
            l.to_str().unwrap(),
        ],
    );
    assert!(s.registry().join("l/locked").is_file());
    let verbose = s.ok(&s.main, &["worktree", "list", "-v"]);
    assert!(verbose.contains("locked: on a stick"), "{verbose}");
    let porcelain = s.ok(&s.main, &["worktree", "list", "--porcelain"]);
    assert!(
        porcelain.contains("locked on a stick") && porcelain.contains("branch refs/heads/l"),
        "{porcelain}"
    );
    let err = s.fails(&s.main, &["worktree", "remove", l.to_str().unwrap()]);
    assert!(err.contains("locked"), "{err}");
    let err = s.fails(
        &s.main,
        &["worktree", "move", l.to_str().unwrap(), "../moved"],
    );
    assert!(err.contains("locked"), "{err}");
    s.ok(&s.main, &["worktree", "unlock", l.to_str().unwrap()]);

    let moved = s.root.join("moved");
    s.ok(
        &s.main,
        &[
            "worktree",
            "move",
            l.to_str().unwrap(),
            moved.to_str().unwrap(),
        ],
    );
    assert!(!l.exists() && moved.join("a.txt").exists());
    assert_eq!(s.branch(&moved), "l");
    assert!(
        s.ok(&s.main, &["worktree", "list"])
            .contains(moved.to_str().unwrap())
    );
    let none = s.fails(&s.main, &["worktree", "remove", s.main.to_str().unwrap()]);
    assert!(none.contains("main working tree"), "{none}");

    fs::remove_dir_all(&moved).unwrap();
    let list = s.ok(&s.main, &["worktree", "list"]);
    assert!(list.contains("prunable"), "{list}");
    let said = s.all(&s.main, &["worktree", "prune", "-n", "-v"]);
    assert!(said.contains("Removing worktrees/l"), "{said}");
    assert!(s.registry().join("l").exists(), "a dry run keeps it");
    s.ok(&s.main, &["worktree", "prune"]);
    assert!(!s.registry().exists());
    // The branch stays, as in git.
    assert!(s.ok(&s.main, &["branch"]).contains("  l"));
}

#[test]
fn remove_refuses_work_that_would_be_lost() {
    let s = Site::new();
    let l = s.link("l");
    let path = l.to_str().unwrap();
    s.write(&l, "a.txt", "edit\n");
    for what in [
        "an edited file",
        "a staged file",
        "an untracked file",
        "a merge",
    ] {
        let err = s.fails(&s.main, &["worktree", "remove", path]);
        assert!(err.contains("modified or untracked"), "{what}: {err}");
        match what {
            "an edited file" => {
                s.ok(&l, &["add", "a.txt"]);
            }
            "a staged file" => {
                s.ok(&l, &["commit", "-m", "staged"]);
                s.write(&l, "new.txt", "u\n");
            }
            "an untracked file" => {
                fs::remove_file(l.join("new.txt")).unwrap();
                s.ok(&s.main, &["switch", "-c", "other"]);
                s.commit(&s.main, "a.txt", "main side\n", "m");
                s.ok(&l, &["branch", "side"]);
                s.write(&l, "a.txt", "l side\n");
                s.ok(&l, &["commit", "-am", "l"]);
                let out = s.run_with(&l, &[], &["merge", "other"]);
                assert!(!out.status.success());
            }
            _ => {}
        }
    }
    assert!(l.exists());
    s.ok(&s.main, &["worktree", "remove", "-f", path]);
    assert!(!l.exists() && !s.registry().exists());
}

#[test]
fn a_moved_or_deleted_tree_says_so_and_repair_fixes_the_links() {
    let s = Site::new();
    let l = s.link("l");
    // The linked folder moved by hand.
    let l2 = s.root.join("l2");
    fs::rename(&l, &l2).unwrap();
    let list = s.ok(&s.main, &["worktree", "list"]);
    assert!(list.contains("prunable"), "{list}");
    assert_eq!(s.branch(&l2), "l", "it still finds its repository");
    s.ok(&l2, &["worktree", "repair"]);
    let list = s.ok(&s.main, &["worktree", "list"]);
    assert!(
        list.contains(l2.to_str().unwrap()) && !list.contains("prunable"),
        "{list}"
    );

    // The main workspace moved by hand: the linked tree names what to do, and repair from the new place fixes it.
    let moved = s.root.join("moved");
    fs::rename(&s.main, &moved).unwrap();
    let err = s.fails(&l2, &["status"]);
    assert!(
        err.contains("repair") && err.contains("repository"),
        "{err}"
    );
    s.ok(&moved, &["worktree", "repair", l2.to_str().unwrap()]);
    assert_eq!(s.branch(&l2), "l");
    assert_eq!(s.ok(&l2, &["worktree", "list"]).lines().count(), 2);

    // The main workspace gone: a clear message, and no file of the tree is touched.
    fs::remove_dir_all(&moved).unwrap();
    let err = s.fails(&l2, &["log"]);
    assert!(err.contains("repository"), "{err}");
    assert!(l2.join("a.txt").exists());
}

#[test]
fn worktree_outside_a_repository_is_refused_and_so_is_a_workspace_without_the_store() {
    let s = Site::new();
    let out = s.run_with(&s.root.join("home"), &[], &["worktree", "list"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).contains("not one"),
        "{}",
        text(&out.stderr)
    );

    let plain = s.root.join("plain");
    fs::create_dir_all(plain.join(".pyn/local_only")).unwrap();
    fs::write(
        plain.join(".pyn/local_only/config.toml"),
        "server = \"http://127.0.0.1:1\"\nrepo = \"a/b\"\n",
    )
    .unwrap();
    let err = s.fails(&plain, &["worktree", "list"]);
    assert!(
        err.contains("local store") && err.contains("migrate"),
        "{err}"
    );
}

#[test]
fn content_that_never_came_from_a_server_is_named_and_nothing_is_made() {
    let s = Site::new();
    let store = s.main.join(".pyn/local_only/store");
    let main = fs::read_to_string(store.join("refs/heads/main")).unwrap();
    fs::create_dir_all(store.join("refs/remotes/origin")).unwrap();
    fs::write(store.join("refs/remotes/origin/main"), main).unwrap();
    let state = fs::read_to_string(s.main.join(".pyn/local_only/state/files.toml")).unwrap();
    let at = state.find("[files.\"d/b.txt\"]").unwrap();
    let hash = state[at..]
        .lines()
        .find_map(|l| l.strip_prefix("hash = \""))
        .unwrap()
        .trim_end_matches('"')
        .to_string();
    fs::remove_file(store.join("objects").join(&hash[..2]).join(&hash[2..])).unwrap();
    let err = s.fails(&s.main, &["worktree", "add", "../x"]);
    assert!(
        err.contains("never downloaded") || err.contains("connect it again"),
        "{err}"
    );
    assert!(!s.root.join("x").exists() && !s.registry().exists());
}

#[test]
fn get_commit_in_a_linked_work_tree_names_what_is_missing() {
    let s = Site::new();
    let l = s.link("l");
    let err = s.fails(&l, &["get", "a.txt", "--commit", "deadbeef"]);
    assert!(err.contains("deadbeef"), "{err}");

    let store = s.main.join(".pyn/local_only/store");
    let state = fs::read_to_string(s.main.join(".pyn/local_only/state/files.toml")).unwrap();
    let at = state.find("[files.\"d/b.txt\"]").unwrap();
    let hash = state[at..]
        .lines()
        .find_map(|l| l.strip_prefix("hash = \""))
        .unwrap()
        .trim_end_matches('"')
        .to_string();
    fs::remove_file(store.join("objects").join(&hash[..2]).join(&hash[2..])).unwrap();
    let err = s.fails(&l, &["get", "d/b.txt", "--commit", "HEAD"]);
    assert!(err.contains("never downloaded"), "{err}");
}
