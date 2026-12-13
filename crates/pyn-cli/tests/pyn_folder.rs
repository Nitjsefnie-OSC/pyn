//! Any file in `.pyn/` is an ordinary file of the repository, and nothing in `.pyn/local_only/` ever is (pyn#2326).
#![cfg(unix)]

use crate::{common, gitsrv};

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use common::gitfix::Repo;
use common::{Env, REPO, start};

fn clone_to(env: &Env, name: &str) -> PathBuf {
    let ws = env.dir(name);
    let home = env.dir("home");
    env.ok(
        &home,
        "alice",
        &["clone", &env.source(REPO), ws.to_str().unwrap()],
    );
    pyn_git::canonicalize(&ws).unwrap()
}

fn write(ws: &Path, path: &str, text: &str) {
    let at = ws.join(path);
    fs::create_dir_all(at.parent().unwrap()).unwrap();
    fs::write(at, text).unwrap();
}

fn read(ws: &Path, path: &str) -> String {
    fs::read_to_string(ws.join(path)).unwrap()
}

/// Files with a planned name, a nested one, and one nobody meant to add.
const SHARED: [&str; 5] = [
    ".pyn/.DS_Store",
    ".pyn/CODEOWNERS",
    ".pyn/templates/issue.md",
    ".pyn/pipelines/build.toml",
    ".pyn/other/local_only/x",
];

#[test]
fn a_file_with_no_meaning_to_pyn_is_added_pushed_cloned_and_switched_like_any_other() {
    let env = start();
    env.seed("alice", "a.txt", "one", None);
    let ws = clone_to(&env, "ws");
    let run = |args: &[&str]| env.ok(&ws, "alice", args);
    run(&["switch", "-c", "more"]);
    for path in SHARED {
        write(&ws, path, path);
    }
    write(&ws, "a.txt", "two");
    run(&["add", "-A"]);
    run(&["commit", "-m", "shared files"]);
    assert_eq!(run(&["status", "--porcelain"]), "");

    run(&["switch", "main"]);
    assert!(SHARED.iter().all(|p| !ws.join(p).exists()));
    assert!(ws.join(".pyn/local_only/config.toml").exists());
    run(&["merge", "more"]);
    run(&["push"]);

    let other = clone_to(&env, "other");
    for path in SHARED {
        assert_eq!(read(&other, path), path);
    }

    write(&ws, ".pyn/CODEOWNERS", "edited");
    write(&ws, ".pyn/new", "untracked");
    run(&["stash", "-u"]);
    assert_eq!(read(&ws, ".pyn/CODEOWNERS"), ".pyn/CODEOWNERS");
    assert!(!ws.join(".pyn/new").exists());
    run(&["stash", "pop"]);
    assert_eq!(read(&ws, ".pyn/CODEOWNERS"), "edited");
    assert_eq!(read(&ws, ".pyn/new"), "untracked");
}

#[test]
fn ignore_rules_apply_in_the_folder_and_a_link_to_the_ignore_file_is_a_link() {
    let env = start();
    env.seed("alice", "a.txt", "one", None);
    let ws = clone_to(&env, "ws");
    write(&ws, ".pyn/ignore", ".DS_Store\n");
    write(&ws, ".pyn/hooks/.DS_Store", "x");
    write(&ws, ".pyn/hooks/note", "x");
    symlink(".pyn/ignore", ws.join(".pynignore")).unwrap();
    env.ok(&ws, "alice", &["add", "-A"]);
    env.ok(&ws, "alice", &["commit", "-m", "rules"]);
    env.ok(&ws, "alice", &["push"]);
    let other = clone_to(&env, "other");
    assert!(other.join(".pyn/hooks/note").exists());
    assert!(!other.join(".pyn/hooks/.DS_Store").exists());
    assert_eq!(
        fs::read_link(other.join(".pynignore")).unwrap(),
        Path::new(".pyn/ignore")
    );
}

#[test]
fn a_committed_hook_is_never_run() {
    let env = start();
    env.seed("alice", "a.txt", "one", None);
    let ws = clone_to(&env, "ws");
    for hook in ["pre-commit", "commit-msg", "post-checkout", "pre-push"] {
        let path = format!(".pyn/hooks/{hook}");
        write(&ws, &path, "#!/bin/sh\ntouch \"$(dirname \"$0\")/ran\"\n");
        fs::set_permissions(ws.join(path), fs::Permissions::from_mode(0o755)).unwrap();
    }
    for args in [
        &["add", "-A"][..],
        &["commit", "-m", "hooks"],
        &["switch", "-c", "b"],
        &["switch", "main"],
        &["push"],
    ] {
        env.ok(&ws, "alice", args);
        assert!(!ws.join(".pyn/hooks/ran").exists(), "{args:?}");
    }
}

#[test]
fn local_state_is_never_staged_stashed_or_moved_in_any_spelling() {
    let env = start();
    env.seed("alice", "a.txt", "one", None);
    let ws = clone_to(&env, "ws");
    let spellings = ["local_only", "LOCAL_ONLY", "local_only.", "LOCAL_~1"];
    for name in spellings {
        write(&ws, &format!(".pyn/{name}/secret"), "token");
    }
    let empty = |what: &str| {
        let staged = env.ok(&ws, "alice", &["diff", "--cached", "--name-only"]);
        assert_eq!(staged, "", "{what}");
    };
    for name in spellings {
        let path = format!(".pyn/{name}/secret");
        for args in [
            &["add", "-A"][..],
            &["add", "-f", ".pyn"],
            &["add", "-f", &path],
            &["commit", "-m", "x", &path],
            &["mv", &path, "public"],
            &["mv", "a.txt", &path],
            &["stash", "-u"],
        ] {
            env.run(&ws, "alice", args);
            empty(&format!("{args:?}"));
            assert_eq!(read(&ws, &path), "token", "{args:?}");
            assert_eq!(read(&ws, "a.txt"), "one", "{args:?}");
            assert!(!ws.join("public").exists(), "{args:?}");
        }
    }
    assert_eq!(env.ok(&ws, "alice", &["status", "--porcelain"]), "");
}

#[test]
fn a_git_repository_takes_files_of_the_folder_but_never_the_local_state() {
    let f = Repo::new("sha1");
    let root = f.main.clone();
    let git = |args: &[&str]| gitsrv::run(&root, args);
    fs::create_dir_all(root.join(".pyn/local_only")).unwrap();
    write(&root, ".pyn/local_only/config.toml", "server = \"x\"\n");
    write(&root, ".pyn/CODEOWNERS", "* @alice\n");
    f.ok(&["add", "-f", ".pyn"]);
    assert_eq!(git(&["ls-files", ".pyn"]), ".pyn/CODEOWNERS\n");
    f.ok(&["commit", "-m", "owners"]);

    // git itself has no such rule, so what it staged stops pyn's commit and stash
    git(&["add", "-f", ".pyn/local_only/config.toml"]);
    let head = git(&["rev-parse", "HEAD"]);
    for args in [
        &["commit", "-m", "x"][..],
        &["commit", "-am", "x"],
        &["stash"],
    ] {
        let (code, err) = f.fails(args);
        assert_eq!(code, 128, "{err}");
        assert!(err.contains(".pyn/local_only/config.toml"), "{err}");
        assert_eq!(git(&["rev-parse", "HEAD"]), head);
    }
    f.ok(&["rm", "--cached", ".pyn/local_only/config.toml"]);

    let patch = "diff --git a/.pyn/Local_Only/x b/.pyn/Local_Only/x\nnew file mode 100644\n\
                 --- /dev/null\n+++ b/.pyn/Local_Only/x\n@@ -0,0 +1 @@\n+a\n";
    let file = root.join(".git/p");
    fs::write(&file, patch).unwrap();
    for args in [
        &["apply"][..],
        &["apply", "--index"],
        &["apply", "--cached"],
    ] {
        let (_, err) = f.fails(&[args, &[file.to_str().unwrap()]].concat());
        assert!(err.contains("refusing path"), "{args:?}: {err}");
    }
    assert!(!root.join(".pyn/Local_Only").exists());
}

#[test]
fn a_pyn_folder_that_is_a_link_never_stages_the_local_state_behind_it() {
    let env = start();
    env.seed("alice", "a.txt", "one", None);
    let ws = clone_to(&env, "ws");
    write(&ws, ".pyn/CODEOWNERS", "* @alice\n");
    fs::rename(ws.join(".pyn"), ws.join("shared")).unwrap();
    symlink("shared", ws.join(".pyn")).unwrap();
    for args in [
        &["add", "-A"][..],
        &["add", "shared"],
        &["add", "-f", "shared"],
        &["add", "-f", ".pyn"],
    ] {
        env.run(&ws, "alice", args);
        let staged = env.ok(&ws, "alice", &["diff", "--cached", "--name-only"]);
        assert!(!staged.contains("local_only"), "{args:?}: {staged}");
        assert!(!staged.lines().any(|l| l == ".pyn"), "{args:?}: {staged}");
    }
    assert!(ws.join("shared/local_only/config.toml").exists());
}

#[test]
fn a_pyn_folder_that_is_a_link_never_stages_the_local_state_in_a_git_repository() {
    let f = Repo::new("sha1");
    let root = f.main.clone();
    write(&root, ".pyn/local_only/config.toml", "server = \"x\"\n");
    write(&root, ".pyn/CODEOWNERS", "* @alice\n");
    fs::rename(root.join(".pyn"), root.join("shared")).unwrap();
    symlink("shared", root.join(".pyn")).unwrap();
    for args in [
        &["add", "-A"][..],
        &["add", "shared"],
        &["add", "-f", "shared"],
        &["add", "-f", ".pyn"],
    ] {
        f.run_in(&root, args);
        let staged = gitsrv::run(&root, &["ls-files"]);
        assert!(!staged.contains("local_only"), "{args:?}: {staged}");
        assert!(!staged.lines().any(|l| l == ".pyn"), "{args:?}: {staged}");
    }
    assert!(staged_has(&root, "shared/CODEOWNERS"));
}

#[test]
fn a_commit_holding_local_state_behind_a_linked_pyn_is_not_written_by_switch_or_reset() {
    let f = Repo::new("sha1");
    let root = f.main.clone();
    let main = gitsrv::run(&root, &["rev-parse", "--abbrev-ref", "HEAD"]);
    let main = main.trim();
    gitsrv::run(&root, &["reset", "-q", "--hard"]);
    gitsrv::run(&root, &["checkout", "-q", "-b", "other"]);
    write(&root, "shared/local_only/config.toml", "server = \"x\"\n");
    gitsrv::run(&root, &["add", "-f", "shared/local_only/config.toml"]);
    gitsrv::run(&root, &["commit", "-qm", "oops"]);
    gitsrv::run(&root, &["checkout", "-q", main]);
    write(&root, "shared/CODEOWNERS", "* @alice\n");
    symlink("shared", root.join(".pyn")).unwrap();
    for args in [&["switch", "other"][..], &["reset", "--hard", "other"]] {
        let (code, _) = f.fails(args);
        assert_ne!(code, 0, "{args:?}");
        assert!(
            !root.join("shared/local_only/config.toml").exists(),
            "{args:?}"
        );
    }
}

fn staged_has(root: &Path, path: &str) -> bool {
    gitsrv::run(root, &["ls-files"]).lines().any(|l| l == path)
}

#[test]
fn a_move_beyond_a_link_is_refused_in_a_git_repository() {
    let f = Repo::new("sha1");
    let root = f.main.clone();
    let tracked = gitsrv::run(&root, &["ls-files"]);
    let file = tracked.lines().next().unwrap().to_string();
    fs::create_dir_all(root.join("elsewhere")).unwrap();
    symlink("elsewhere", root.join("lnk")).unwrap();
    let (code, _) = f.fails(&["mv", &file, "lnk/moved"]);
    assert_ne!(code, 0);
    assert!(root.join(&file).exists());
    assert!(!root.join("elsewhere/moved").exists());
    assert_eq!(gitsrv::run(&root, &["ls-files"]), tracked);
}

#[test]
fn a_push_refuses_commits_that_hold_the_local_state_but_not_those_the_remote_has() {
    let f = Repo::new("sha1");
    let root = f.main.clone();
    let remote = root.parent().unwrap().join("remote.git");
    gitsrv::init(&remote, "sha1", true);
    let url = remote.to_str().unwrap();
    gitsrv::run(&root, &["remote", "add", "origin", url]);
    let branch = gitsrv::run(&root, &["rev-parse", "--abbrev-ref", "HEAD"]);
    let branch = branch.trim();
    write(&root, ".pyn/local_only/config.toml", "server = \"x\"\n");
    gitsrv::run(&root, &["add", "-f", ".pyn/local_only/config.toml"]);
    gitsrv::run(&root, &["commit", "-qm", "oops"]);
    let bad = gitsrv::run(&root, &["rev-parse", "HEAD"]);
    let (code, err) = f.fails(&["push", "origin", branch]);
    assert_ne!(code, 0);
    assert!(
        err.contains(bad.trim()) && err.contains(".pyn/local_only"),
        "{err}"
    );
    assert_eq!(gitsrv::run(&remote, &["for-each-ref"]), "");

    // what the remote already holds is not judged again
    gitsrv::run(&root, &["push", "-q", "--no-verify", "origin", branch]);
    assert_ne!(gitsrv::run(&remote, &["for-each-ref"]), "");
    gitsrv::run(
        &root,
        &["rm", "-q", "--cached", ".pyn/local_only/config.toml"],
    );
    write(&root, "later.txt", "x");
    f.ok(&["add", "later.txt"]);
    f.ok(&["commit", "-m", "later"]);
    f.ok(&["push", "origin", branch]);
}

#[test]
fn a_new_branch_is_not_judged_for_old_commits_the_remote_holds_when_the_remote_moved() {
    let f = Repo::new("sha1");
    let root = f.main.clone();
    let remote = root.parent().unwrap().join("remote.git");
    gitsrv::init(&remote, "sha1", true);
    let url = remote.to_str().unwrap();
    gitsrv::run(&root, &["remote", "add", "origin", url]);
    let branch = gitsrv::run(&root, &["rev-parse", "--abbrev-ref", "HEAD"]);
    let branch = branch.trim();
    write(&root, ".pyn/local_only/config.toml", "server = \"x\"\n");
    gitsrv::run(&root, &["add", "-f", ".pyn/local_only/config.toml"]);
    gitsrv::run(&root, &["commit", "-qm", "oops"]);
    let old = gitsrv::run(&root, &["rev-parse", "HEAD"]);
    gitsrv::run(
        &root,
        &["rm", "-q", "--cached", ".pyn/local_only/config.toml"],
    );
    gitsrv::run(&root, &["commit", "-qm", "undo"]);
    gitsrv::run(&root, &["push", "-q", "origin", branch]);

    let mate = root.parent().unwrap().join("mate");
    gitsrv::run(root.parent().unwrap(), &["clone", "-q", url, "mate"]);
    write(&mate, "mate.txt", "x");
    gitsrv::run(&mate, &["add", "mate.txt"]);
    gitsrv::run(
        &mate,
        &[
            "-c",
            "user.name=m",
            "-c",
            "user.email=m@x",
            "commit",
            "-qm",
            "mate",
        ],
    );
    gitsrv::run(&mate, &["push", "-q", "origin", "HEAD"]);

    fs::remove_file(root.join(".pyn/local_only/config.toml")).unwrap();
    gitsrv::run(&root, &["checkout", "-q", "-b", "topic", old.trim()]);
    gitsrv::run(
        &root,
        &["rm", "-q", "--cached", ".pyn/local_only/config.toml"],
    );
    write(&root, "topic.txt", "x");
    gitsrv::run(&root, &["add", "topic.txt"]);
    gitsrv::run(&root, &["commit", "-qm", "topic"]);
    f.ok(&["push", "origin", "topic"]);
}

#[test]
fn the_files_pyn_reads_cannot_be_staged_as_links() {
    let env = start();
    env.seed("alice", "a.txt", "one", None);
    let ws = clone_to(&env, "ws");
    write(&ws, "rules", "*.tmp\n");
    for name in ["ignore", "pyn.toml"] {
        symlink("../rules", ws.join(".pyn").join(name)).unwrap();
        for args in [&["add", "-A"][..], &["add", "-f", &format!(".pyn/{name}")]] {
            env.run(&ws, "alice", args);
            let staged = env.ok(&ws, "alice", &["diff", "--cached", "--name-only"]);
            assert!(!staged.contains(".pyn/"), "{name} {args:?}: {staged}");
        }
        fs::remove_file(ws.join(".pyn").join(name)).unwrap();
    }
}

#[test]
fn the_files_pyn_reads_cannot_be_staged_as_links_in_a_git_repository() {
    let f = Repo::new("sha1");
    let root = f.main.clone();
    write(&root, "rules", "*.tmp\n");
    for name in ["ignore", "pyn.toml"] {
        fs::create_dir_all(root.join(".pyn")).unwrap();
        symlink("../rules", root.join(".pyn").join(name)).unwrap();
        let (code, err) = f.fails(&["add", "-f", &format!(".pyn/{name}")]);
        assert_ne!(code, 0, "{err}");
        assert!(!gitsrv::run(&root, &["ls-files"]).contains(".pyn/"));
        // git itself stages it, and pyn's commit then refuses the tree
        gitsrv::run(&root, &["add", "-f", &format!(".pyn/{name}")]);
        let head = gitsrv::run(&root, &["rev-parse", "HEAD"]);
        let (code, err) = f.fails(&["commit", "-m", "x"]);
        assert_ne!(code, 0, "{err}");
        assert_eq!(gitsrv::run(&root, &["rev-parse", "HEAD"]), head);
        gitsrv::run(&root, &["rm", "-q", "--cached", &format!(".pyn/{name}")]);
        fs::remove_file(root.join(".pyn").join(name)).unwrap();
    }
}
