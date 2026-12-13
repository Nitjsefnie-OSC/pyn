//! In a git repository a tracked folder replaced by a symbolic link holds nothing: the files behind the link are gone, as
//! git has it, and their content is neither shown nor stored (pyn#2318). Each step runs in real git as well.
#![cfg(unix)]

use crate::behavior::{Format, Ran, Snapshot, Stderr, assert_same_behavior};
use crate::gitsrv;

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

const SECRET: &str = "SECRET\n";

/// The folder `git` or `pyn`, each with its own `repo` and the `elsewhere` its link leads to.
struct Pair {
    root: tempfile::TempDir,
}

impl Pair {
    /// `d` is tracked on every branch and now a link to a folder with the same names: `a` and `sub/c` have other
    /// content, `b` the same. On `changed` the files of `d` differ, on `without` they are gone.
    fn new() -> Self {
        let pair = Pair {
            root: tempfile::tempdir().unwrap(),
        };
        for tool in ["git", "pyn"] {
            let repo = pair.repo(tool);
            gitsrv::init(&repo, "sha1", false);
            let git = |args: &[&str]| gitsrv::run(&repo, args);
            git(&["symbolic-ref", "HEAD", "refs/heads/main"]);
            for (path, text) in [("d/a", "one\n"), ("d/b", "two\n"), ("d/sub/c", "deep\n")] {
                write(&repo, path, text);
            }
            write(&repo, "f", "f\n");
            git(&["add", "."]);
            git(&["commit", "-qm", "base"]);
            git(&["checkout", "-qb", "changed"]);
            write(&repo, "d/a", "changed\n");
            write(&repo, "d/b", "changed\n");
            git(&["commit", "-qam", "changed"]);
            git(&["checkout", "-qb", "without", "main"]);
            git(&["rm", "-qr", "d"]);
            git(&["commit", "-qm", "without"]);
            git(&["checkout", "-q", "main"]);
            write(&repo, "f", "f\nmore\n");
            git(&["commit", "-qam", "more"]);

            let outside = pair.outside(tool);
            write(&outside, "a", SECRET);
            write(&outside, "b", "two\n");
            write(&outside, "sub/c", SECRET);
            fs::remove_dir_all(repo.join("d")).unwrap();
            symlink("../elsewhere", repo.join("d")).unwrap();
        }
        pair
    }

    fn repo(&self, tool: &str) -> PathBuf {
        self.root.path().join(tool).join("repo")
    }

    fn outside(&self, tool: &str) -> PathBuf {
        self.root.path().join(tool).join("elsewhere")
    }

    fn run(&self, tool: &str, args: &[&str]) -> Ran {
        let repo = self.repo(tool);
        let mut cmd = match tool {
            "git" => gitsrv::git(&repo),
            _ => Command::new(env!("CARGO_BIN_EXE_pyn")),
        };
        let out = cmd
            .args(args)
            .current_dir(&repo)
            .env("HOME", self.root.path())
            .env("PYN_CONFIG_DIR", self.root.path().join("config"))
            .env_remove("PYN_SERVER")
            .env_remove("PYN_REPO")
            .env_remove("PYN_DIR")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_EDITOR", "true")
            .envs([
                ("GIT_AUTHOR_NAME", "t"),
                ("GIT_AUTHOR_EMAIL", "t@example.com"),
                ("GIT_AUTHOR_DATE", "1700000000 +0000"),
                ("GIT_COMMITTER_NAME", "t"),
                ("GIT_COMMITTER_EMAIL", "t@example.com"),
                ("GIT_COMMITTER_DATE", "1700000000 +0000"),
            ])
            .output()
            .unwrap();
        Ran {
            code: out.status.code().unwrap(),
            stdout: out.stdout,
            stderr: out.stderr,
        }
    }

    /// Runs `args` in both: the same exit status, output and repository, the files behind the link as they were, and
    /// their content not among the objects.
    fn same(&self, args: &[&str], format: Format) {
        self.compare(args, format, self.run("git", args), self.run("pyn", args));
    }

    /// As `same`, where the status of git for the refusal depends on its version (1 or 128).
    fn same_or_refused(&self, args: &[&str]) {
        let (mut git, pyn) = (self.run("git", args), self.run("pyn", args));
        assert_eq!(git.code == 0, pyn.code == 0, "{args:?}");
        git.code = pyn.code;
        self.compare(args, Format::Human, git, pyn);
    }

    fn compare(&self, args: &[&str], format: Format, git: Ran, pyn: Ran) {
        let what = args.join(" ");
        assert!(!pyn.out().contains("SECRET"), "{what}: {}", pyn.out());
        assert_same_behavior(
            &what,
            format,
            Stderr::Ignored,
            (&git, &self.repo("git")),
            (&pyn, &self.repo("pyn")),
        );
        let outside = self.outside("pyn");
        for (path, text) in [("a", SECRET), ("b", "two\n"), ("sub/c", SECRET)] {
            assert_eq!(
                fs::read_to_string(outside.join(path)).unwrap(),
                text,
                "{what}"
            );
        }
        assert!(
            !stored(&self.repo("pyn")),
            "{what} stored the content behind the link"
        );
    }
}

fn write(dir: &Path, path: &str, text: &str) {
    let at = dir.join(path);
    fs::create_dir_all(at.parent().unwrap()).unwrap();
    fs::write(at, text).unwrap();
}

/// Whether the content behind the link is an object of the repository, reachable or not.
fn stored(repo: &Path) -> bool {
    let blob = pyn_object::hash_object(
        pyn_object::Algorithm::Sha1,
        pyn_object::Kind::Blob,
        SECRET.as_bytes(),
    )
    .unwrap();
    let found = gitsrv::git(repo)
        .args(["cat-file", "-e", &blob.to_hex()])
        .output()
        .unwrap();
    found.status.success()
}

#[test]
fn status_and_diff_show_the_files_as_deleted() {
    let pair = Pair::new();
    for args in [
        &["status", "--porcelain"][..],
        &["diff"],
        &["diff", "--raw"],
        &["diff", "--numstat"],
        &["diff", "HEAD"],
        &["diff", "changed"],
        &["diff", "--name-status", "without"],
        &["diff", "changed", "--", "d/a"],
        &["diff", "--cached"],
    ] {
        pair.same(args, Format::Machine);
    }
}

#[test]
fn staging_and_commit_record_them_as_deleted() {
    for args in [
        &["add", "-A"][..],
        &["add", "."],
        &["add", "-u"],
        &["add", "d"],
        &["commit", "-am", "x"],
        &["commit", "-a", "--amend", "--no-edit"],
    ] {
        Pair::new().same(args, Format::Human);
    }
    for args in [&["add", "d/a"][..], &["add", "-N", "d/a"]] {
        Pair::new().same(args, Format::Human);
    }
}

#[test]
fn stash_refuses_and_changes_nothing() {
    for args in [
        &["stash"][..],
        &["stash", "-u"],
        &["stash", "push", "-k"],
        &["stash", "push", "--", "d/a"],
        &["stash", "push", "--", "f"],
    ] {
        Pair::new().same_or_refused(args);
    }
}

#[test]
fn a_command_that_changes_files_takes_one_behind_the_link_for_a_local_change() {
    for args in [
        &["switch", "changed"][..],
        &["switch", "without"],
        &["switch", "--force", "changed"],
        &["reset", "--keep", "changed"],
        &["reset", "--hard"],
        &["restore", "d/a"],
        &["rm", "d/a"],
        &["rm", "d/b"],
        &["rm", "--cached", "d/a"],
        &["cherry-pick", "changed"],
        &["apply", "--index", "p"],
    ] {
        let pair = Pair::new();
        for tool in ["git", "pyn"] {
            let repo = pair.repo(tool);
            let patch = gitsrv::run(&repo, &["diff", "main~", "changed"]);
            fs::write(repo.join("p"), patch).unwrap();
        }
        pair.same(args, Format::Human);
    }
}

#[test]
fn a_merge_over_the_link_is_refused_with_nothing_changed() {
    // git stops with another exit status, from the stash it makes first
    let pair = Pair::new();
    let before = Snapshot::of(&pair.repo("pyn"));
    for tool in ["git", "pyn"] {
        assert_ne!(pair.run(tool, &["merge", "changed"]).code, 0, "{tool}");
        assert_eq!(Snapshot::of(&pair.repo(tool)), before, "{tool}");
    }
}
