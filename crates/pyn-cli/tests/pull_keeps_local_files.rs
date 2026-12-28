//! Bringing server files into the work tree refuses before anything changes when an untracked file is in the way,
//! as git does (#2553), and `pull --abort` refuses to drop edits made after the merge (#2554).

use crate::common;
use crate::common::start_without_shared_numbers;

use std::path::{Path, PathBuf};

use common::{Env, REPO, make_writable, start};

fn clone_with(env: &Env, name: &str, extra: &[&str]) -> PathBuf {
    let ws = env.dir(name);
    let source = env.source(REPO);
    let mut args = vec!["clone"];
    args.extend(extra);
    args.extend([source.as_str(), ws.to_str().unwrap()]);
    env.ok(&env.dir("home"), "alice", &args);
    pyn_git::canonicalize(&ws).unwrap()
}

const MODES: [&[&str]; 2] = [&[], &["--no-local-store"]];

fn write(ws: &Path, path: &str, text: &str) {
    let target = ws.join(path);
    if let Some(dir) = target.parent() {
        std::fs::create_dir_all(dir).unwrap();
    }
    if target.exists() {
        make_writable(&target);
    }
    std::fs::write(target, text).unwrap();
}

fn read(ws: &Path, path: &str) -> String {
    std::fs::read_to_string(ws.join(path)).unwrap()
}

fn refused(env: &Env, ws: &Path, args: &[&str]) -> String {
    let out = env.run(ws, "alice", args);
    assert_eq!(
        out.status.code(),
        Some(1),
        "pyn {args:?} should exit 1: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn seeded(extra: &[&str]) -> (Env, PathBuf) {
    seeded_on(start(), extra)
}

fn seeded_on(env: Env, extra: &[&str]) -> (Env, PathBuf) {
    env.seed("alice", "Source/a.cpp", "one\n", None);
    env.seed("alice", "Source/b.cpp", "bee\n", None);
    let ws = clone_with(&env, "ws", extra);
    (env, ws)
}

#[test]
fn an_untracked_file_in_the_way_stops_pull_and_update_before_anything_changes() {
    for extra in MODES {
        for cmd in ["pull", "update"] {
            let (env, ws) = seeded(extra);
            env.seed("alice", "u.txt", "theirs\n", None);
            env.seed("alice", "other.txt", "other\n", None);
            write(&ws, "u.txt", "mine\n");
            let err = refused(&env, &ws, &[cmd]);
            assert!(err.contains("u.txt") && !err.contains("other.txt"), "{err}");
            assert_eq!(read(&ws, "u.txt"), "mine\n");
            assert!(!ws.join("other.txt").exists(), "{extra:?} {cmd}");
            let status = env.ok(&ws, "alice", &["status", "--porcelain"]);
            assert!(status.contains("?? u.txt"), "{status}");

            std::fs::remove_file(ws.join("u.txt")).unwrap();
            env.ok(&ws, "alice", &[cmd]);
            assert_eq!(read(&ws, "u.txt"), "theirs\n");
            assert_eq!(read(&ws, "other.txt"), "other\n");
        }
    }
}

#[test]
fn a_diverged_pull_and_a_rebase_refuse_over_an_untracked_file_too() {
    for pull in [&["pull", "--no-rebase"][..], &["pull", "--rebase"][..]] {
        let (env, ws) = seeded(&[]);
        write(&ws, "Source/b.cpp", "local\n");
        env.ok(&ws, "alice", &["add", "Source/b.cpp"]);
        env.ok(&ws, "alice", &["commit", "-m", "local"]);
        env.seed("alice", "u.txt", "theirs\n", None);
        write(&ws, "u.txt", "mine\n");
        let err = refused(&env, &ws, pull);
        assert!(err.contains("u.txt"), "{err}");
        assert_eq!(read(&ws, "u.txt"), "mine\n");
        assert_eq!(read(&ws, "Source/b.cpp"), "local\n");
        let status = env.ok(&ws, "alice", &["status"]);
        assert!(
            !status.contains("merge") && !status.contains("rebase"),
            "{status}"
        );
    }
}

#[test]
fn a_copy_with_the_same_content_and_an_ignored_file_are_no_obstacle() {
    for extra in MODES {
        let (env, ws) = seeded(extra);
        env.seed("alice", "same.txt", "s\n", None);
        env.seed("alice", "x.log", "theirs\n", None);
        write(&ws, "same.txt", "s\n");
        write(&ws, ".pyn/ignore", "*.log\n");
        write(&ws, "x.log", "mine\n");
        env.ok(&ws, "alice", &["pull"]);
        assert_eq!(read(&ws, "same.txt"), "s\n");
        assert_eq!(read(&ws, "x.log"), "theirs\n");
        let status = env.ok(&ws, "alice", &["status", "--porcelain"]);
        assert!(
            !status.contains("same.txt") && !status.contains("x.log"),
            "{status}"
        );
    }
}

#[test]
fn a_file_where_a_folder_goes_and_a_folder_where_a_file_goes_lose_nothing() {
    for extra in MODES {
        let (env, ws) = seeded(extra);
        env.seed("alice", "d/f.txt", "in\n", None);
        write(&ws, "d", "a file\n");
        let err = refused(&env, &ws, &["pull"]);
        assert!(err.contains('d'), "{err}");
        assert_eq!(read(&ws, "d"), "a file\n");

        let (env, ws) = seeded(extra);
        env.seed("alice", "e", "file\n", None);
        write(&ws, "e/keep.txt", "mine\n");
        let err = refused(&env, &ws, &["pull"]);
        assert!(err.contains("e/keep.txt") || err.contains('e'), "{err}");
        assert_eq!(read(&ws, "e/keep.txt"), "mine\n");
    }
}

/// A merge stopped on a conflict in `Source/a.cpp` that brought `Source/b.cpp` in cleanly and added `new.txt`, and the
/// command that gives it up: `pull --abort` with the local store, `merge --abort` without.
fn stopped_merge(stored: bool) -> (Env, PathBuf, &'static [&'static str]) {
    let (env, ws) = seeded(if stored { &[] } else { &["--no-local-store"] });
    let theirs = |ws: &Path| {
        write(ws, "Source/a.cpp", "from the server\n");
        write(ws, "Source/b.cpp", "bee from the server\n");
        write(ws, "new.txt", "new\n");
        env.ok(
            ws,
            "alice",
            &[
                "commit",
                "Source/a.cpp",
                "Source/b.cpp",
                "new.txt",
                "-m",
                "theirs",
            ],
        );
    };
    if stored {
        let other = clone_with(&env, "other", &["--no-local-store"]);
        theirs(&other);
        write(&ws, "Source/a.cpp", "from here\n");
        env.ok(&ws, "alice", &["add", "Source/a.cpp"]);
        env.ok(&ws, "alice", &["commit", "-m", "local"]);
        refused(&env, &ws, &["pull", "--no-rebase"]);
        return (env, ws, &["pull", "--abort"]);
    }
    env.ok(&ws, "alice", &["switch", "-c", "feature"]);
    theirs(&ws);
    env.ok(&ws, "alice", &["switch", "main"]);
    write(&ws, "Source/a.cpp", "from here\n");
    env.ok(&ws, "alice", &["commit", "Source/a.cpp", "-m", "local"]);
    refused(&env, &ws, &["merge", "feature"]);
    (env, ws, &["merge", "--abort"])
}

#[test]
fn an_abort_refuses_to_drop_an_edit_made_after_the_merge() {
    for stored in [true, false] {
        for (path, staged) in [
            ("Source/b.cpp", false),
            ("Source/b.cpp", true),
            ("new.txt", false),
            ("new.txt", true),
        ] {
            let (env, ws, abort) = stopped_merge(stored);
            let merged = read(&ws, path);
            write(&ws, path, "my edit\n");
            if staged {
                env.ok(&ws, "alice", &["add", path]);
            }
            let err = env.fails(&ws, "alice", abort);
            assert!(err.contains(path), "{stored} {path} {staged}: {err}");
            assert!(err.contains("nothing was changed"), "{err}");
            assert_eq!(read(&ws, path), "my edit\n");
            assert!(
                read(&ws, "Source/a.cpp").contains("<<<<<<<"),
                "still stopped"
            );

            // Putting the merged content back goes on.
            write(&ws, path, &merged);
            if staged {
                env.ok(&ws, "alice", &["restore", "--staged", path]);
            }
            env.ok(&ws, "alice", abort);
            assert_eq!(read(&ws, "Source/a.cpp"), "from here\n");
            assert_eq!(read(&ws, "Source/b.cpp"), "bee\n");
            assert!(!ws.join("new.txt").exists());
        }
    }
}

#[test]
fn an_abort_without_edits_after_the_merge_and_over_a_conflicted_file_works_as_before() {
    for stored in [true, false] {
        let (env, ws, abort) = stopped_merge(stored);
        write(&ws, "Source/a.cpp", "my resolution\n");
        write(&ws, "unrelated.txt", "untracked\n");
        env.ok(&ws, "alice", abort);
        assert_eq!(read(&ws, "Source/a.cpp"), "from here\n");
        assert_eq!(read(&ws, "Source/b.cpp"), "bee\n");
        assert_eq!(read(&ws, "unrelated.txt"), "untracked\n");
    }
}

#[test]
fn a_locally_changed_shared_file_stops_pull_and_update_so_a_teammates_change_survives() {
    for extra in MODES {
        for cmd in ["pull", "update"] {
            for staged in [false, true] {
                let (env, ws) = seeded(extra);
                env.seed("alice", "Source/a.cpp", "one\nbob\n", Some(1));
                env.seed("alice", "other.txt", "other\n", None);
                write(&ws, "Source/a.cpp", "alice\none\n");
                if staged {
                    env.ok(&ws, "alice", &["add", "Source/a.cpp"]);
                }
                if staged && cmd == "pull" && extra.is_empty() {
                    let out = env.run(&ws, "alice", &[cmd]);
                    assert!(!out.status.success());
                } else {
                    let err = refused(&env, &ws, &[cmd]);
                    assert!(
                        err.contains("Source/a.cpp") && !err.contains("other.txt"),
                        "{err}"
                    );
                }
                assert_eq!(read(&ws, "Source/a.cpp"), "alice\none\n");
                assert!(!ws.join("other.txt").exists(), "{extra:?} {cmd} {staged}");

                env.ok(&ws, "alice", &["restore", "--staged", "Source/a.cpp"]);
                env.ok(&ws, "alice", &["checkout", "--", "Source/a.cpp"]);
                env.ok(&ws, "alice", &[cmd]);
                assert_eq!(read(&ws, "Source/a.cpp"), "one\nbob\n");
            }
        }
    }
}

#[test]
fn an_exclusive_copy_update_skips_cannot_be_published_over_the_newer_revision() {
    for extra in MODES {
        for modified in [true, false] {
            let env = start();
            env.seed("alice", "Content/m.umap", "map one", None);
            let ws = clone_with(&env, "ws", extra);
            env.seed("bob", "Content/m.umap", "map two", Some(1));
            if modified {
                env.ok(&ws, "alice", &["edit", "Content/m.umap"]);
            } else {
                env.seed("bob", "Content/n.umap", "bob", None);
            }
            let path = if modified {
                "Content/m.umap"
            } else {
                "Content/n.umap"
            };
            write(&ws, path, "alice's map");
            let out = env.ok(&ws, "alice", &["update"]);
            assert!(out.contains(&format!("skipped {path}")), "{out}");
            env.run(&ws, "alice", &["lock", path]);
            env.run(&ws, "alice", &["add", path]);
            let commit = env.run(&ws, "alice", &["commit", "-m", "mine"]);
            let push = env.run(&ws, "alice", &["push"]);
            let fresh = clone_with(&env, "check", &[]);
            assert_eq!(
                read(&fresh, path),
                if modified { "map two" } else { "bob" },
                "{extra:?} modified={modified} commit={:?} {} push={:?} {}",
                commit.status.code(),
                String::from_utf8_lossy(&commit.stderr),
                push.status.code(),
                String::from_utf8_lossy(&push.stderr)
            );
        }
    }
}

#[test]
fn an_untracked_exclusive_file_stops_every_pull_until_one_side_is_kept() {
    for (pull, diverged) in [
        (&["pull"][..], false),
        (&["pull", "--rebase"][..], true),
        (&["pull", "--no-rebase"][..], true),
    ] {
        let (env, ws) = seeded(&[]);
        if diverged {
            write(&ws, "Source/a.cpp", "from here\n");
            env.ok(&ws, "alice", &["commit", "-a", "-m", "local"]);
            // The merge stops on a conflict, which writes the files another way than a clean one.
            env.seed("bob", "Source/a.cpp", "from bob\n", Some(1));
        }
        env.seed("bob", "Content/n.umap", "bob", None);
        write(&ws, "Content/n.umap", "mine");
        let err = refused(&env, &ws, pull);
        assert!(
            err.contains("Content/n.umap") && err.contains("--keep-mine"),
            "{pull:?}: {err}"
        );
        assert_eq!(read(&ws, "Content/n.umap"), "mine");
        if diverged {
            assert_eq!(read(&ws, "Source/a.cpp"), "from here\n");
            continue;
        }
        env.ok(&ws, "alice", &["lock", "--keep-mine", "Content/n.umap"]);
        env.ok(&ws, "alice", pull);
        env.ok(&ws, "alice", &["commit", "-a", "-m", "mine"]);
        env.ok(&ws, "alice", &["push"]);
        let fresh = clone_with(&env, "check", &[]);
        assert_eq!(read(&fresh, "Content/n.umap"), "mine");
    }
}

/// The server's newest commit, read through a clone that has just been made.
fn server_tip(env: &Env) -> String {
    let fresh = clone_with(env, "tip", &[]);
    let out = env.ok(&fresh, "alice", &["log", "-n", "1", "--format=%H"]);
    out.trim().to_string()
}

#[test]
fn a_staged_new_file_stops_an_update_that_brings_another_one() {
    for extra in MODES {
        for cmd in [&["update"][..], &["update", "--revision", "HEAD"][..]] {
            let (env, ws) = seeded(extra);
            env.seed("bob", "u.txt", "bob\n", None);
            // With a store `HEAD` is the local tip, so the server's is named by its hash.
            let tip = server_tip(&env);
            let cmd: Vec<&str> = cmd
                .iter()
                .map(|a| if *a == "HEAD" { tip.as_str() } else { a })
                .collect();
            write(&ws, "u.txt", "mine\n");
            env.ok(&ws, "alice", &["add", "u.txt"]);
            let err = refused(&env, &ws, &cmd);
            assert!(err.contains("u.txt"), "{err}");
            assert_eq!(read(&ws, "u.txt"), "mine\n");
            // Without the store this is the server's to refuse.
            env.run(&ws, "alice", &["commit", "-m", "mine"]);
            env.run(&ws, "alice", &["push"]);
            let fresh = clone_with(&env, "check", &[]);
            assert_eq!(read(&fresh, "u.txt"), "bob\n", "{extra:?}");
        }

        let (env, ws) = seeded(extra);
        env.seed("bob", "u.txt", "same\n", None);
        write(&ws, "u.txt", "same\n");
        env.ok(&ws, "alice", &["add", "u.txt"]);
        env.ok(&ws, "alice", &["update"]);
        assert_eq!(env.ok(&ws, "alice", &["status", "--porcelain"]), "");
    }
}

#[test]
fn updating_one_file_does_not_hide_that_another_one_is_behind() {
    for staged in [false, true] {
        let (env, ws) = seeded(&[]);
        env.seed("bob", "Source/b.cpp", "bob\n", Some(1));
        env.ok(&ws, "alice", &["update", "Source/a.cpp"]);
        env.ok(&ws, "alice", &["update"]);
        // With every file brought the branch is at the server's commit, so a commit pushes as it is.
        write(&ws, "Source/b.cpp", "bob\nalice\n");
        env.ok(&ws, "alice", &["commit", "-a", "-m", "alice"]);
        env.ok(&ws, "alice", &["push"]);

        env.seed("bob", "e.txt", "1\n2\n3\n4\n5\n6\n", None);
        env.ok(&ws, "alice", &["pull"]);
        env.seed("bob", "e.txt", "1\n2\n3\n4\n5\nbob\n", Some(1));
        env.seed("bob", "other.txt", "other\n", None);
        write(&ws, "e.txt", "alice\n2\n3\n4\n5\n6\n");
        if staged {
            env.ok(&ws, "alice", &["add", "e.txt"]);
        }
        env.ok(&ws, "alice", &["update", "other.txt"]);
        assert_eq!(read(&ws, "other.txt"), "other\n");
        env.ok(&ws, "alice", &["commit", "-a", "-m", "alice"]);
        refused(&env, &ws, &["push"]);
        env.ok(&ws, "alice", &["pull"]);
        env.ok(&ws, "alice", &["push"]);
        let fresh = clone_with(&env, "check", &[]);
        assert_eq!(read(&fresh, "e.txt"), "alice\n2\n3\n4\n5\nbob\n");
        assert_eq!(read(&fresh, "other.txt"), "other\n");
    }
}

#[test]
fn an_older_revision_than_the_branch_has_is_not_brought_to_a_shared_file() {
    let (env, ws) = seeded(&[]);
    env.seed("bob", "Source/a.cpp", "one\nbob\n", Some(1));
    env.ok(&ws, "alice", &["pull"]);
    let err = env.fails(&ws, "alice", &["update", "--revision", "HEAD~1"]);
    assert!(err.contains("Source/a.cpp"), "{err}");
    assert_eq!(read(&ws, "Source/a.cpp"), "one\nbob\n");
}

#[test]
fn a_change_that_was_reverted_on_the_server_leaves_a_local_edit_in_place() {
    for extra in MODES {
        for diverged in [None, Some("--rebase"), Some("--no-rebase")] {
            if !extra.is_empty() && diverged.is_some() {
                continue;
            }
            let (env, ws) = seeded(extra);
            env.seed("bob", "Source/a.cpp", "two\n", Some(1));
            env.seed("bob", "Source/a.cpp", "one\n", Some(2));
            env.seed("bob", "Source/b.cpp", "bob\n", Some(1));
            let mut cmd = vec!["pull"];
            if let Some(how) = diverged {
                write(&ws, "local.txt", "local\n");
                env.ok(&ws, "alice", &["add", "local.txt"]);
                env.ok(&ws, "alice", &["commit", "-m", "local"]);
                cmd.push(how);
            }
            write(&ws, "Source/a.cpp", "alice\n");
            if diverged == Some("--rebase") {
                cmd.push("--autostash");
            }
            env.ok(&ws, "alice", &cmd);
            assert_eq!(read(&ws, "Source/a.cpp"), "alice\n", "{cmd:?}");
            assert_eq!(read(&ws, "Source/b.cpp"), "bob\n", "{cmd:?}");
            env.ok(&ws, "alice", &["commit", "-a", "-m", "alice"]);
            env.run(&ws, "alice", &["push"]);
            let fresh = clone_with(&env, "check", &[]);
            assert_eq!(read(&fresh, "Source/a.cpp"), "alice\n");
            assert_eq!(read(&fresh, "Source/b.cpp"), "bob\n");
        }
    }
}

#[test]
fn a_file_created_or_edited_during_the_download_is_left_alone() {
    // Over the size a fetch brings along, so the store has to ask for it too.
    let big = "bob\n".repeat(400_000);
    for extra in MODES {
        for (cmd, path) in [
            ("update", "new.txt"),
            ("pull", "new.txt"),
            ("pull", "Source/a.cpp"),
        ] {
            let (env, ws) = seeded_on(start_without_shared_numbers(), extra);
            let base = (path != "new.txt").then_some(1);
            env.seed("bob", path, &big, base);
            env.front.hold("/objects/");
            let child = env.spawn(&ws, "alice", &[cmd]);
            env.front.wait_held();
            write(&ws, path, "mine\n");
            env.front.let_go();
            let out = child.wait_with_output().unwrap();
            assert_eq!(out.status.code(), Some(1), "{extra:?} {cmd} {path}");
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(err.contains(path), "{err}");
            assert_eq!(read(&ws, path), "mine\n");
            // The branch did not move past it, so the next pull still refuses.
            let err = refused(&env, &ws, &["pull"]);
            assert!(err.contains(path), "{err}");
            std::fs::remove_file(ws.join(path)).unwrap();
            env.ok(&ws, "alice", &["pull"]);
            assert_eq!(read(&ws, path), big);
        }
    }
}

#[test]
fn concluding_a_merge_keeps_an_unstaged_edit_made_after_it() {
    for stored in [true, false] {
        for path in ["Source/b.cpp", "new.txt"] {
            let (env, ws, _) = stopped_merge(stored);
            write(&ws, path, "my edit\n");
            write(&ws, "Source/a.cpp", "resolved\n");
            env.ok(&ws, "alice", &["add", "Source/a.cpp"]);
            if stored {
                // The server moves on before the merge is concluded.
                env.seed(
                    "bob",
                    path,
                    "later\n",
                    Some(if path == "new.txt" { 1 } else { 2 }),
                );
            }
            env.ok(&ws, "alice", &["commit", "-m", "merge"]);
            assert_eq!(read(&ws, path), "my edit\n", "{stored} {path}");
            let status = env.ok(&ws, "alice", &["status", "--porcelain"]);
            assert_eq!(status.trim(), format!("M {path}"), "{stored}");
            env.ok(&ws, "alice", &["checkout", "--", path]);
            let merged = match path {
                "new.txt" => "new\n",
                _ => "bee from the server\n",
            };
            assert_eq!(read(&ws, path), merged);
        }
    }
}

#[test]
fn an_abort_takes_back_a_file_that_holds_no_edit() {
    for stored in [true, false] {
        for how in ["checkout", "own content", "staged", "staged all"] {
            let (env, ws, abort) = stopped_merge(stored);
            match how {
                "checkout" => {
                    env.ok(&ws, "alice", &["checkout", "--", "Source/b.cpp"]);
                }
                "own content" => write(&ws, "Source/b.cpp", "bee\n"),
                "staged" => {
                    env.ok(&ws, "alice", &["add", "Source/b.cpp"]);
                }
                _ => {
                    write(&ws, "Source/a.cpp", "resolved\n");
                    env.ok(&ws, "alice", &["add", "."]);
                }
            }
            env.ok(&ws, "alice", abort);
            assert_eq!(read(&ws, "Source/a.cpp"), "from here\n", "{stored} {how}");
            assert_eq!(read(&ws, "Source/b.cpp"), "bee\n", "{stored} {how}");
            assert!(!ws.join("new.txt").exists());
            assert_eq!(env.ok(&ws, "alice", &["status", "--porcelain"]), "");
        }
    }
}

#[test]
fn a_changed_file_that_becomes_exclusive_is_not_committed_over_the_newer_revision() {
    for staged in [false, true] {
        let env = start();
        let rules = |more: &str| {
            format!("[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\"{more}]\n")
        };
        env.seed("alice", ".pyn/pyn.toml", &rules(""), None);
        env.seed("alice", "map.bin", "one", None);
        let ws = clone_with(&env, "ws", &[]);
        env.seed("alice", "map.bin", "two", Some(1));
        let seed = env.dir("seed");
        env.ok(&seed, "alice", &["lock", ".pyn/pyn.toml"]);
        env.seed("alice", ".pyn/pyn.toml", &rules(", \"map.bin\""), Some(1));
        write(&ws, "map.bin", "mine");
        if staged {
            env.ok(&ws, "alice", &["add", "map.bin"]);
        }
        let out = env.ok(&ws, "alice", &["update"]);
        assert!(out.contains("skipped map.bin"), "{out}");
        let err = env.fails(&ws, "alice", &["commit", "-a", "-m", "mine"]);
        assert!(err.contains("--keep-mine"), "{err}");
        env.ok(&ws, "alice", &["lock", "--keep-mine", "map.bin"]);
        env.ok(&ws, "alice", &["commit", "-a", "-m", "mine"]);
        env.ok(&ws, "alice", &["push"]);
    }
}

#[test]
fn a_lock_on_one_file_does_not_hide_that_another_one_is_behind() {
    let (env, ws) = seeded(&[]);
    env.seed("bob", "Content/m.umap", "map", None);
    env.ok(&ws, "alice", &["pull"]);
    env.seed("bob", "Source/a.cpp", "one\n2\n3\nbob\n", Some(1));
    env.seed("bob", "Content/m.umap", "map two", Some(1));
    write(&ws, "Source/a.cpp", "alice\none\n");
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    assert_eq!(read(&ws, "Content/m.umap"), "map two");
    write(&ws, "Content/m.umap", "map three");
    env.ok(&ws, "alice", &["commit", "-a", "-m", "alice"]);
    refused(&env, &ws, &["push"]);
    let out = env.run(&ws, "alice", &["pull"]);
    if !out.status.success() {
        assert!(read(&ws, "Source/a.cpp").contains("<<<<<<<"));
        write(&ws, "Source/a.cpp", "alice\none\n2\n3\nbob\n");
        env.ok(&ws, "alice", &["add", "Source/a.cpp"]);
        env.ok(&ws, "alice", &["commit", "-m", "merge"]);
    }
    env.ok(&ws, "alice", &["push"]);
    let fresh = clone_with(&env, "check", &[]);
    assert_eq!(read(&fresh, "Source/a.cpp"), "alice\none\n2\n3\nbob\n");
    assert_eq!(read(&fresh, "Content/m.umap"), "map three");
}

#[test]
fn a_server_merge_keeps_an_edit_of_a_file_whose_content_it_does_not_change() {
    let (env, ws) = seeded(&["--no-local-store"]);
    env.ok(&ws, "alice", &["switch", "-c", "feature"]);
    for text in ["two\n", "one\n"] {
        write(&ws, "Source/a.cpp", text);
        env.ok(&ws, "alice", &["commit", "Source/a.cpp", "-m", "change"]);
    }
    write(&ws, "new.txt", "new\n");
    env.ok(&ws, "alice", &["commit", "new.txt", "-m", "new"]);
    env.ok(&ws, "alice", &["switch", "main"]);
    write(&ws, "Source/a.cpp", "my edit\n");
    env.ok(&ws, "alice", &["merge", "feature"]);
    assert_eq!(read(&ws, "new.txt"), "new\n");
    assert_eq!(read(&ws, "Source/a.cpp"), "my edit\n");
    env.ok(&ws, "alice", &["commit", "Source/a.cpp", "-m", "mine"]);
}

#[test]
fn a_file_pyn_does_not_track_outlives_the_deletion_of_the_one_on_the_server() {
    for how in ["--rebase", "--no-rebase"] {
        let (env, ws) = seeded(&[]);
        env.seed("bob", "Content/n.umap", "bob", None);
        write(&ws, "Content/n.umap", "mine");
        let out = env.ok(&ws, "alice", &["update"]);
        assert!(out.contains("skipped Content/n.umap"), "{out}");
        write(&ws, "Source/a.cpp", "from here\n");
        env.ok(&ws, "alice", &["commit", "-a", "-m", "local"]);
        let other = clone_with(&env, "other", &[]);
        env.ok(&other, "alice", &["lock", "Content/n.umap"]);
        env.ok(&other, "alice", &["rm", "Content/n.umap"]);
        env.ok(&other, "alice", &["commit", "-m", "gone"]);
        env.ok(&other, "alice", &["push"]);
        env.seed("bob", "Source/a.cpp", "from bob\n", Some(1));
        env.run(&ws, "alice", &["pull", how]);
        assert_eq!(read(&ws, "Content/n.umap"), "mine", "{how}");
    }
}

const MAP: &str = "Content/m.umap";
const NEW_MAP: &str = "Content/new map.umap";

/// Alice's workspace after her lock brought in Bob's newer map while her branch stays behind: `Source/a.cpp` is newer on
/// the server too. With `local` she has an unpublished commit.
fn taken_map(local: bool) -> (Env, PathBuf) {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one\n", None);
    env.seed("alice", "Source/b.cpp", "bee\n", None);
    env.seed("bob", MAP, "first", None);
    let ws = clone_with(&env, "ws", &[]);
    if local {
        commit(&env, &ws, "Source/b.cpp", "local\n");
    }
    env.seed("bob", MAP, "bob", Some(1));
    env.seed("bob", "Source/a.cpp", "from bob\n", Some(1));
    env.ok(&ws, "alice", &["lock", MAP]);
    assert_eq!(read(&ws, MAP), "bob");
    (env, ws)
}

fn commit(env: &Env, ws: &Path, path: &str, text: &str) {
    write(ws, path, text);
    env.ok(ws, "alice", &["add", path]);
    env.ok(ws, "alice", &["commit", "-m", path]);
}

fn recorded(ws: &Path) -> u64 {
    let text = std::fs::read_to_string(ws.join(".pyn/local_only/state/files.toml")).unwrap();
    let state: toml::Table = text.parse().unwrap();
    state["files"][MAP]["revision"].as_integer().unwrap() as u64
}

fn map_status(env: &Env, ws: &Path) -> (u64, bool) {
    let out = env.ok(ws, "alice", &["status", "--json"]);
    let doc: serde_json::Value = serde_json::from_str(&out).unwrap();
    let files = doc["files"].as_array().unwrap();
    // A clean file that nobody has locked is not listed.
    let Some(map) = files.iter().find(|f| f["path"] == MAP) else {
        return (recorded(ws), false);
    };
    let states = map["states"].as_array().unwrap();
    (
        map["revision"].as_u64().unwrap(),
        states.iter().any(|s| s == "modified"),
    )
}

#[test]
fn a_map_that_a_lock_brought_in_is_carried_through_every_command_that_moves_files() {
    type Journey = (&'static str, fn(&Env, &Path, &dyn Fn(&str)));
    let journeys: [Journey; 7] = [
        ("switch", |env, ws, check| {
            env.ok(ws, "alice", &["switch", "-c", "work"]);
            check("on the new branch");
            commit(env, ws, "w.txt", "w\n");
            env.ok(ws, "alice", &["switch", "main"]);
            check("back");
        }),
        ("switch to an older commit", |env, ws, check| {
            commit(env, ws, "w.txt", "w\n");
            env.ok(ws, "alice", &["switch", "--detach", "HEAD~1"]);
            check("there");
            env.ok(ws, "alice", &["switch", "main"]);
        }),
        ("stash", |env, ws, _| {
            write(ws, "Source/b.cpp", "stashed\n");
            env.ok(ws, "alice", &["stash"]);
            assert_eq!(read(ws, MAP), "bob");
            assert_eq!(map_status(env, ws), (2, false));
            env.ok(ws, "alice", &["stash", "pop"]);
            assert_eq!(read(ws, "Source/b.cpp"), "stashed\n");
            env.ok(ws, "alice", &["checkout", "--", "Source/b.cpp"]);
        }),
        ("stash over a pull", |env, ws, _| {
            write(ws, "new.txt", "new\n");
            env.ok(ws, "alice", &["stash", "-u"]);
            env.ok(ws, "alice", &["pull"]);
            env.ok(ws, "alice", &["stash", "pop"]);
            std::fs::remove_file(ws.join("new.txt")).unwrap();
        }),
        ("pull --abort", |env, ws, _| {
            commit(env, ws, "Source/a.cpp", "from here\n");
            for how in ["--no-rebase", "--rebase"] {
                let mut args = vec!["pull", how];
                if how == "--rebase" {
                    args.push("--autostash");
                }
                refused(env, ws, &args);
                assert!(read(ws, "Source/a.cpp").contains("<<<<<<<"), "{how}");
                env.ok(ws, "alice", &["pull", "--abort"]);
            }
            assert_eq!(read(ws, "Source/a.cpp"), "from here\n");
            env.ok(ws, "alice", &["reset", "--soft", "HEAD~1"]);
            env.ok(ws, "alice", &["restore", "--staged", "Source/a.cpp"]);
            env.ok(ws, "alice", &["checkout", "--", "Source/a.cpp"]);
        }),
        ("merge --abort", |env, ws, check| {
            env.ok(ws, "alice", &["switch", "-c", "work"]);
            commit(env, ws, "Source/b.cpp", "work\n");
            env.ok(ws, "alice", &["switch", "main"]);
            commit(env, ws, "Source/b.cpp", "main\n");
            refused(env, ws, &["merge", "work"]);
            check("stopped");
            env.ok(ws, "alice", &["merge", "--abort"]);
            check("aborted");
            refused(env, ws, &["merge", "work"]);
            write(ws, "Source/b.cpp", "both\n");
            env.ok(ws, "alice", &["add", "Source/b.cpp"]);
            env.ok(ws, "alice", &["commit", "-m", "merge"]);
        }),
        ("rebase", |env, ws, check| {
            env.ok(ws, "alice", &["switch", "-c", "work"]);
            commit(env, ws, "w.txt", "w\n");
            env.ok(ws, "alice", &["switch", "main"]);
            commit(env, ws, "m.txt", "m\n");
            env.ok(ws, "alice", &["switch", "work"]);
            env.ok(ws, "alice", &["rebase", "--autostash", "main"]);
            assert_eq!(read(ws, "m.txt"), "m\n");
            check("rebased");
            env.ok(ws, "alice", &["switch", "main"]);
        }),
    ];
    let walk = |(name, journey): Journey| {
        for local in [false, true] {
            for edited in [false, true] {
                let (env, ws) = taken_map(local);
                let text = if edited { "bob, then alice" } else { "bob" };
                if edited {
                    write(&ws, MAP, text);
                }
                let case = format!("{name}, local commit {local}, edited {edited}");
                let check = |at: &str| {
                    assert_eq!(read(&ws, MAP), text, "{case}: {at}");
                    assert_eq!(map_status(&env, &ws), (2, edited), "{case}: {at}");
                };
                journey(&env, &ws, &check);
                check("at the end");

                commit(&env, &ws, MAP, "bob, then alice, published");
                // A merge commit cannot be replayed.
                let how = match local && name != "merge --abort" {
                    true => "--rebase",
                    false => "--no-rebase",
                };
                env.ok(&ws, "alice", &["pull", how]);
                env.ok(&ws, "alice", &["push"]);
                let fresh = clone_with(&env, "check", &[]);
                assert_eq!(read(&fresh, MAP), "bob, then alice, published", "{case}");
                assert_eq!(read(&fresh, "Source/a.cpp"), "from bob\n", "{case}");
            }
        }
    };
    std::thread::scope(|scope| {
        for journey in journeys {
            scope.spawn(move || walk(journey));
        }
    });
}

#[test]
fn an_edit_of_a_shared_file_updated_on_its_own_moves_with_a_new_branch_and_a_stash() {
    let (env, ws) = seeded(&[]);
    env.seed("bob", "Source/a.cpp", "one\nbob\n", Some(1));
    env.seed("bob", "Source/b.cpp", "bob\n", Some(1));
    env.ok(&ws, "alice", &["update", "Source/a.cpp"]);
    write(&ws, "Source/a.cpp", "alice\none\nbob\n");
    env.ok(&ws, "alice", &["switch", "-c", "work"]);
    env.ok(&ws, "alice", &["switch", "main"]);
    env.ok(&ws, "alice", &["stash"]);
    assert_eq!(read(&ws, "Source/a.cpp"), "one\nbob\n");
    env.ok(&ws, "alice", &["pull"]);
    env.ok(&ws, "alice", &["stash", "pop"]);
    assert_eq!(read(&ws, "Source/a.cpp"), "alice\none\nbob\n");
}

#[test]
fn a_shared_file_updated_to_one_side_of_a_merge_is_committed_and_pushed() {
    let path = "Source/a.cpp";
    let text = |first: &str, last: &str| format!("{first}\n2\n3\n4\n5\n6\n7\n{last}\n");
    let walk = |numbers: bool, side: &str| {
        let case = format!("numbers {numbers}, merged as {side}");
        let env = match numbers {
            true => start(),
            false => start_without_shared_numbers(),
        };
        env.seed("alice", path, &text("1", "8"), None);
        let ws = clone_with(&env, "ws", &[]);
        let bob = clone_with(&env, "bob", &[]);
        env.ok(&bob, "alice", &["switch", "-c", "feature"]);
        commit(&env, &bob, path, &text("feature", "8"));
        env.ok(&bob, "alice", &["push", "-u", "origin", "feature"]);
        env.ok(&bob, "alice", &["switch", "main"]);
        commit(&env, &bob, path, &text("main", "8"));
        env.ok(&bob, "alice", &["push"]);
        refused(&env, &bob, &["merge", "feature"]);
        write(&bob, path, &text(side, "8"));
        env.ok(&bob, "alice", &["add", path]);
        env.ok(&bob, "alice", &["commit", "-m", "merge"]);
        env.ok(&bob, "alice", &["push"]);

        env.ok(&ws, "alice", &["update", path]);
        assert_eq!(read(&ws, path), text(side, "8"), "{case}");
        commit(&env, &ws, path, &text(side, "mine"));
        env.ok(&ws, "alice", &["pull", "--no-rebase"]);
        env.ok(&ws, "alice", &["push"]);
        let fresh = clone_with(&env, "check", &[]);
        assert_eq!(read(&fresh, path), text(side, "mine"), "{case}");
    };
    std::thread::scope(|scope| {
        for numbers in [false, true] {
            for side in ["main", "feature"] {
                scope.spawn(move || walk(numbers, side));
            }
        }
    });
}

#[test]
fn a_lock_does_not_make_an_edit_of_the_older_map_win() {
    let (env, ws) = taken_map(true);
    env.ok(&ws, "alice", &["update", "--revision", "HEAD~1", MAP]);
    assert_eq!(read(&ws, MAP), "first");
    commit(&env, &ws, MAP, "first, then alice");
    let err = refused(&env, &ws, &["pull", "--no-rebase"]);
    assert!(err.contains(MAP), "{err}");
    env.ok(&ws, "alice", &["pull", "--abort"]);
    env.fails(&ws, "alice", &["push"]);
    assert_eq!(read(&clone_with(&env, "check", &[]), MAP), "bob");
}

#[test]
fn a_version_after_the_taken_one_replaces_it_unless_it_was_edited() {
    let moves: [&[&str]; 4] = [
        &["switch", "--detach", "origin/main"],
        &["switch", "-c", "later", "origin/main"],
        &["merge", "origin/main"],
        &["rebase", "origin/main"],
    ];
    let walk = |args: &[&str]| {
        for local in [false, true] {
            let case = format!("{args:?}, local commit {local}");
            let (env, ws) = taken_map(local);
            // A branch that follows none.
            env.ok(&ws, "alice", &["switch", "-c", "work"]);
            let other = clone_with(&env, "other", &[]);
            env.ok(&ws, "alice", &["unlock", MAP]);
            env.ok(&other, "alice", &["lock", MAP]);
            commit(&env, &other, MAP, "third");
            env.ok(&other, "alice", &["push"]);
            env.ok(&ws, "alice", &["fetch"]);
            write(&ws, MAP, "edited");
            let out = env.run(&ws, "alice", args);
            assert!(!out.status.success(), "{case}");
            assert_eq!(read(&ws, MAP), "edited", "{case}");
            env.ok(&ws, "alice", &["checkout", "--yes", "--", MAP]);
            env.ok(&ws, "alice", args);
            assert_eq!(read(&ws, MAP), "third", "{case}");
            assert_eq!(map_status(&env, &ws), (3, false), "{case}");
        }
    };
    std::thread::scope(|scope| {
        for args in moves {
            scope.spawn(move || walk(args));
        }
    });
}

/// The map's revision 2 is on main and 3 on feature, both made on the first. Alice has 3 by her lock while her feature
/// and main are both still at 1.
fn map_on_two_lines() -> (Env, PathBuf) {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one\n", None);
    env.seed("alice", "Source/b.cpp", "bee\n", None);
    env.seed("bob", MAP, "first", None);
    let bob = clone_with(&env, "bob", &[]);
    env.ok(&bob, "alice", &["switch", "-c", "feature"]);
    commit(&env, &bob, "f.txt", "feature\n");
    env.ok(&bob, "alice", &["push", "-u", "origin", "feature"]);
    let ws = clone_with(&env, "ws", &[]);
    env.ok(&ws, "alice", &["switch", "feature"]);
    for (branch, text) in [("main", "on main"), ("feature", "on feature")] {
        env.ok(&bob, "alice", &["switch", branch]);
        env.ok(&bob, "alice", &["lock", MAP]);
        commit(&env, &bob, MAP, text);
        commit(&env, &bob, NEW_MAP, text);
        commit(&env, &bob, "Source/a.cpp", &format!("{text}\n"));
        env.ok(&bob, "alice", &["push"]);
    }
    env.ok(&ws, "alice", &["lock", MAP]);
    assert_eq!(map_status(&env, &ws), (3, false));
    (env, ws)
}

#[test]
fn a_map_of_another_branch_does_not_pass_for_newer_than_the_one_a_pull_brings() {
    let walk = |how: &str, local: bool, work: &str| {
        let case = format!("{how}, local commit {local}, {work}");
        let (env, ws) = map_on_two_lines();
        env.ok(&ws, "alice", &["switch", "main"]);
        assert_eq!(read(&ws, MAP), "on feature", "{case}");
        let status = env.ok(&ws, "alice", &["status"]);
        let map = status.lines().find(|l| l.ends_with(MAP));
        let behind = map.is_some_and(|l| l.contains("behind (head r2)"));
        assert!(behind, "{case}: {status}");
        if local {
            commit(&env, &ws, "Source/b.cpp", "local\n");
        }
        match work {
            "edited" => write(&ws, MAP, "mine"),
            "committed" => commit(&env, &ws, MAP, "mine"),
            _ => {}
        }
        if work == "untouched" {
            env.ok(&ws, "alice", &["pull", how]);
            assert_eq!(read(&ws, MAP), "on main", "{case}");
            assert_eq!(map_status(&env, &ws), (2, false), "{case}");
            write(&ws, MAP, "mine");
        } else {
            let rebase_edited = how == "--rebase" && work == "edited";
            let out = env.run(&ws, "alice", &["pull", how]);
            assert!(!out.status.success(), "{case}");
            assert!(rebase_edited || out.status.code() == Some(1), "{case}");
            if work == "committed" {
                env.ok(&ws, "alice", &["pull", "--abort"]);
                assert_eq!(read(&ws, MAP), "mine", "{case}");
                env.fails(&ws, "alice", &["push"]);
                refused(&env, &ws, &["pull", how]);
                write(&ws, MAP, "mine");
            } else {
                assert_eq!(read(&ws, MAP), "mine", "{case}");
                env.ok(&ws, "alice", &["lock", "--keep-mine", MAP]);
                if how == "--no-rebase" {
                    env.ok(&ws, "alice", &["pull", how]);
                } else {
                    env.ok(&ws, "alice", &["pull", how, "--autostash"]);
                }
            }
        }
        assert_eq!(read(&clone_with(&env, "before", &[]), MAP), "on main");
        env.ok(&ws, "alice", &["lock", MAP]);
        env.ok(&ws, "alice", &["add", MAP]);
        env.ok(&ws, "alice", &["commit", "-m", "chosen"]);
        env.ok(&ws, "alice", &["push"]);
        let fresh = clone_with(&env, "check", &[]);
        assert_eq!(read(&fresh, MAP), "mine", "{case}");
        assert_eq!(read(&fresh, "Source/a.cpp"), "on main\n", "{case}");
    };
    std::thread::scope(|scope| {
        for how in ["--no-rebase", "--rebase"] {
            for local in [false, true] {
                for work in ["untouched", "edited", "committed"] {
                    scope.spawn(move || walk(how, local, work));
                }
            }
        }
    });
}

/// [`map_on_two_lines`], where Alice then brought each branch up in this order and committed the same map on it: an edit
/// of revision 2 on main and of 3 on feature.
fn same_map_on_two_lines(order: [&str; 2]) -> (Env, PathBuf) {
    let (env, ws) = map_on_two_lines();
    for branch in order {
        env.ok(&ws, "alice", &["switch", branch]);
        env.ok(&ws, "alice", &["pull"]);
        assert_eq!(read(&ws, MAP), format!("on {branch}"));
        commit(&env, &ws, MAP, "mine");
    }
    (env, ws)
}

/// Pushes `branch`, whose last commit has the map as "mine", and looks at it in a fresh clone.
fn publish_mine(env: &Env, ws: &Path, branch: &str) {
    env.ok(ws, "alice", &["switch", branch]);
    // The push of another branch released it.
    env.ok(ws, "alice", &["lock", MAP]);
    env.ok(ws, "alice", &["push"]);
    let fresh = clone_with(env, &format!("check {branch}"), &[]);
    env.ok(&fresh, "alice", &["switch", branch]);
    assert_eq!(read(&fresh, MAP), "mine", "{branch}");
}

#[test]
fn the_same_map_committed_on_two_branches_is_pushed_on_both() {
    std::thread::scope(|scope| {
        for order in [["main", "feature"], ["feature", "main"]] {
            for pushes in [["main", "feature"], ["feature", "main"]] {
                scope.spawn(move || {
                    let (env, ws) = same_map_on_two_lines(order);
                    for branch in pushes {
                        publish_mine(&env, &ws, branch);
                    }
                });
            }
        }
    });
}

#[test]
fn a_rewritten_commit_stays_made_on_its_revision_beside_the_same_map_on_another_branch() {
    type Way = (&'static str, fn(&Env, &Path));
    // Somebody else's commit on the server's feature.
    let ahead = |env: &Env| {
        let bob = env.dir("bob");
        commit(env, &bob, "n.txt", "n\n");
        env.ok(&bob, "alice", &["push"]);
    };
    let ways: [Way; 6] = [
        ("amend", |env, ws| {
            env.ok(ws, "alice", &["commit", "--amend", "-m", "again"]);
        }),
        ("amend with another file", |env, ws| {
            write(ws, "Source/b.cpp", "more\n");
            env.ok(ws, "alice", &["add", "Source/b.cpp"]);
            env.ok(ws, "alice", &["commit", "--amend", "--no-edit"]);
        }),
        ("pull --rebase", |env, ws| {
            env.ok(ws, "alice", &["pull", "--rebase"]);
        }),
        ("pull --no-rebase", |env, ws| {
            env.ok(ws, "alice", &["pull", "--no-rebase"]);
        }),
        ("cherry-pick", |env, ws| {
            env.ok(ws, "alice", &["branch", "keep"]);
            env.ok(ws, "alice", &["reset", "--hard", "--yes", "origin/feature"]);
            commit(env, ws, "w.txt", "w\n");
            env.ok(ws, "alice", &["cherry-pick", "keep"]);
        }),
        ("squash", |env, ws| {
            write(ws, "Source/b.cpp", "more\n");
            env.ok(ws, "alice", &["add", "Source/b.cpp"]);
            let message = format!("fixup! {MAP}");
            env.ok(ws, "alice", &["commit", "-m", &message]);
            env.ok(ws, "alice", &["rebase", "--autosquash"]);
        }),
    ];
    let walk = |(name, way): Way| {
        let (env, ws) = same_map_on_two_lines(["feature", "main"]);
        env.ok(&ws, "alice", &["switch", "feature"]);
        if name.starts_with("pull") {
            ahead(&env);
        }
        way(&env, &ws);
        assert_eq!(read(&ws, MAP), "mine", "{name}");
        publish_mine(&env, &ws, "feature");
        publish_mine(&env, &ws, "main");
    };
    std::thread::scope(|scope| {
        for way in ways {
            scope.spawn(move || walk(way));
        }
    });
}

#[test]
fn a_pull_keeps_the_locked_map_when_another_branch_has_it_made_on_another_revision() {
    for how in ["--no-rebase", "--rebase"] {
        let (env, ws) = map_on_two_lines();
        // Made on revision 3 while the branch itself is still at 1.
        commit(&env, &ws, MAP, "mine");
        env.ok(&ws, "alice", &["switch", "main"]);
        env.ok(&ws, "alice", &["pull"]);
        commit(&env, &ws, MAP, "mine");
        env.ok(&ws, "alice", &["switch", "feature"]);
        env.ok(&ws, "alice", &["pull", how]);
        assert_eq!(read(&ws, MAP), "mine", "{how}");
        publish_mine(&env, &ws, "feature");
        publish_mine(&env, &ws, "main");
    }
}

#[test]
fn a_map_edited_on_an_older_revision_stays_refused_when_another_branch_has_it_made_on_the_newest() {
    let walk = |order: [&str; 2], how: &str| {
        let case = format!("{order:?}, {how}");
        // Main is at revision 1 and the lock has brought in 2.
        let (env, ws) = taken_map(true);
        env.ok(&ws, "alice", &["fetch"]);
        env.ok(&ws, "alice", &["switch", "-c", "other", "origin/main"]);
        for branch in order {
            env.ok(&ws, "alice", &["switch", branch]);
            let there = if branch == "main" { "first" } else { "bob" };
            assert_eq!(read(&ws, MAP), there, "{case}");
            commit(&env, &ws, MAP, "mine");
        }
        env.ok(&ws, "alice", &["switch", "main"]);
        let err = refused(&env, &ws, &["pull", how]);
        assert!(err.contains(MAP), "{case}: {err}");
        env.ok(&ws, "alice", &["pull", "--abort"]);
        env.fails(&ws, "alice", &["push"]);
        assert_eq!(read(&clone_with(&env, "before", &[]), MAP), "bob", "{case}");

        // The other commit is one of the newest revision whatever main has.
        env.ok(&ws, "alice", &["reset", "--hard", "--yes", "other"]);
        env.ok(&ws, "alice", &["push"]);
        assert_eq!(read(&clone_with(&env, "check", &[]), MAP), "mine", "{case}");
    };
    std::thread::scope(|scope| {
        for order in [["main", "other"], ["other", "main"]] {
            for how in ["--no-rebase", "--rebase"] {
                scope.spawn(move || walk(order, how));
            }
        }
    });
}

#[test]
fn a_commit_on_no_branch_keeps_its_revision_when_the_same_map_is_rebased_on_a_branch() {
    let (env, ws) = taken_map(false);
    env.ok(&ws, "alice", &["pull"]);
    commit(&env, &ws, MAP, "mine");
    // The server's commit with the first map: Bob made two since, and Alice the one above.
    env.ok(&ws, "alice", &["switch", "--detach", "HEAD~3"]);
    assert_eq!(read(&ws, MAP), "first");
    commit(&env, &ws, MAP, "mine");
    let older = ["show", "--no-patch", "--format=%H", "HEAD"];
    let older = env.ok(&ws, "alice", &older);

    env.seed("bob", "Source/b.cpp", "from bob\n", Some(1));
    env.ok(&ws, "alice", &["switch", "main"]);
    env.ok(&ws, "alice", &["pull", "--rebase"]);
    // An amend records the map again, and only commits that a branch reaches keep a record of their own.
    env.ok(&ws, "alice", &["commit", "--amend", "-m", "again"]);
    env.ok(&ws, "alice", &["switch", "-c", "other", older.trim()]);
    let follow = ["branch", "--set-upstream-to=origin/main"];
    env.ok(&ws, "alice", &follow);
    let err = refused(&env, &ws, &["pull", "--no-rebase"]);
    assert!(err.contains(MAP), "{err}");
    env.ok(&ws, "alice", &["pull", "--abort"]);
    assert_eq!(read(&clone_with(&env, "before", &[]), MAP), "bob");

    env.ok(&ws, "alice", &["switch", "main"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(read(&clone_with(&env, "check", &[]), MAP), "mine");
}

#[test]
fn a_commit_killed_before_it_recorded_does_not_count_by_the_same_map_on_another_branch() {
    let walk = |amend: bool, more: bool| {
        let case = format!("amend: {amend}, with another file: {more}");
        let (env, ws) = taken_map(true);
        env.ok(&ws, "alice", &["fetch"]);
        env.ok(&ws, "alice", &["switch", "-c", "topic", "origin/main"]);
        commit(&env, &ws, MAP, "mine");
        env.ok(&ws, "alice", &["switch", "main"]);
        assert_eq!(read(&ws, MAP), "first", "{case}");
        if amend {
            commit(&env, &ws, MAP, "first, then alice");
        }
        write(&ws, MAP, "mine");
        env.ok(&ws, "alice", &["add", MAP]);
        if more {
            write(&ws, "Source/b.cpp", "more\n");
            env.ok(&ws, "alice", &["add", "Source/b.cpp"]);
        }

        // The branch has moved, and the workspace is as it was before.
        let local = ws.join(".pyn/local_only");
        let staged = std::fs::read_dir(local.join("staged")).unwrap();
        let mut files: Vec<PathBuf> = staged.map(|file| file.unwrap().path()).collect();
        for name in ["files.toml", "index.toml", "edit_bases.toml"] {
            files.push(local.join("state").join(name));
        }
        let before = files.into_iter().map(|file| {
            let bytes = std::fs::read(&file).unwrap();
            (file, bytes)
        });
        let before: Vec<(PathBuf, Vec<u8>)> = before.collect();
        let killed: &[&str] = match amend {
            true => &["commit", "--amend", "--no-edit"],
            false => &["commit", "-m", "mine"],
        };
        env.ok(&ws, "alice", killed);
        for (file, bytes) in before {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, bytes).unwrap();
        }

        let err = env.fails(&ws, "alice", &["commit", "-m", "again"]);
        assert!(err.contains("nothing to commit"), "{case}: {err}");
        let err = refused(&env, &ws, &["pull", "--no-rebase"]);
        let conflict = format!("CONFLICT (exclusive): {MAP}");
        assert!(err.contains(&conflict), "{case}: {err}");
        env.ok(&ws, "alice", &["pull", "--abort"]);
        env.fails(&ws, "alice", &["push"]);
        assert_eq!(read(&clone_with(&env, "check", &[]), MAP), "bob", "{case}");

        // The other commit stays one of the newest revision.
        env.ok(&ws, "alice", &["reset", "--hard", "--yes", "topic"]);
        env.ok(&ws, "alice", &["push"]);
        assert_eq!(read(&clone_with(&env, "topic", &[]), MAP), "mine", "{case}");
    };
    std::thread::scope(|scope| {
        for (amend, more) in [(true, true), (true, false), (false, true), (false, false)] {
            scope.spawn(move || walk(amend, more));
        }
    });
}

/// Runs `args` killed before its `at`th change to the workspace, and returns the changes it made up to there.
#[cfg(target_os = "linux")]
fn killed(env: &Env, ws: &Path, args: &[&str], at: usize) -> String {
    let log = env.dir("stop").join("log");
    let _ = std::fs::remove_file(&log);
    let at = at.to_string();
    let vars = [
        (
            "LD_PRELOAD",
            crate::killed_commands::shim().to_str().unwrap(),
        ),
        ("PYN_STOP_AT", at.as_str()),
        ("PYN_STOP_ROOT", ws.to_str().unwrap()),
        ("PYN_STOP_LOG", log.to_str().unwrap()),
    ];
    env.run_with_vars(ws, "alice", args, "UTC", &vars);
    std::fs::read_to_string(log).unwrap_or_default()
}

/// A commit of the map on r1 on `main`, killed just before or just after the branch moves, while `topic` has the same
/// content on r2.
#[cfg(target_os = "linux")]
#[test]
fn a_killed_commit_does_not_come_to_count_as_made_on_the_newer_map() {
    let prepare = |amend: bool| {
        let (env, ws) = taken_map(true);
        let ws = ws.canonicalize().unwrap();
        env.ok(&ws, "alice", &["fetch"]);
        env.ok(&ws, "alice", &["switch", "-c", "topic", "origin/main"]);
        commit(&env, &ws, MAP, "mine");
        env.ok(&ws, "alice", &["switch", "main"]);
        if amend {
            commit(&env, &ws, MAP, "first, then alice");
        }
        write(&ws, MAP, "mine");
        env.ok(&ws, "alice", &["add", MAP]);
        (env, ws)
    };
    let walk = |amend: bool, moved: bool, then: &str| {
        let case = format!("amend: {amend}, branch moved: {moved}, then: {then}");
        let command: &[&str] = match amend {
            true => &["commit", "--amend", "--no-edit"],
            false => &["commit", "-m", "mine"],
        };
        let (env, ws) = prepare(amend);
        let steps = killed(&env, &ws, command, 1_000_000_000);
        let ref_moves = steps
            .lines()
            .find(|l| l.ends_with(" rename .pyn/local_only/store/refs/heads/main"))
            .unwrap_or_else(|| panic!("{case}: {steps}"));
        let at: usize = ref_moves.split(' ').next().unwrap().parse().unwrap();

        let (env, ws) = prepare(amend);
        let tip = env.ok(
            &ws,
            "alice",
            &["show", "--no-patch", "--format=%s%H", "HEAD"],
        );
        killed(&env, &ws, command, at + usize::from(moved));
        let now = env.ok(
            &ws,
            "alice",
            &["show", "--no-patch", "--format=%s%H", "HEAD"],
        );
        assert_eq!(now != tip, moved, "{case}");
        if !moved {
            env.ok(&ws, "alice", command);
        }
        match then {
            "unstaged" => drop(env.ok(&ws, "alice", &["restore", "--staged", MAP])),
            "reset" => drop(env.ok(&ws, "alice", &["reset", "--hard", "--yes"])),
            _ => commit(&env, &ws, MAP, "mine, again"),
        }

        let pull = env.run(&ws, "alice", &["pull", "--no-rebase"]);
        let err = String::from_utf8_lossy(&pull.stderr);
        let conflict = format!("CONFLICT (exclusive): {MAP}");
        assert!(err.contains(&conflict), "{case}: {err}");
        env.ok(&ws, "alice", &["pull", "--abort"]);
        env.fails(&ws, "alice", &["push"]);
        assert_eq!(read(&clone_with(&env, "check", &[]), MAP), "bob", "{case}");

        // The other commit stays one of the newest revision.
        env.ok(&ws, "alice", &["reset", "--hard", "--yes", "topic"]);
        env.ok(&ws, "alice", &["push"]);
        assert_eq!(read(&clone_with(&env, "topic", &[]), MAP), "mine", "{case}");
    };
    std::thread::scope(|scope| {
        for amend in [false, true] {
            for moved in [false, true] {
                for then in ["unstaged", "reset", "edited"] {
                    scope.spawn(move || walk(amend, moved, then));
                }
            }
        }
    });
}

#[test]
fn a_record_written_before_commits_were_told_apart_still_counts_for_its_commit() {
    for recorded in [2, 1] {
        let (env, ws) = map_on_two_lines();
        env.ok(&ws, "alice", &["switch", "main"]);
        env.ok(&ws, "alice", &["pull"]);
        commit(&env, &ws, MAP, "mine");
        let text = format!("[files.\"{MAP}\"]\n{} = {recorded}\n", blob("mine"));
        write(&ws, ".pyn/local_only/state/edit_bases.toml", &text);
        env.ok(&ws, "alice", &["switch", "feature"]);
        env.ok(&ws, "alice", &["pull"]);
        commit(&env, &ws, MAP, "mine");
        if recorded == 2 {
            publish_mine(&env, &ws, "main");
        } else {
            env.ok(&ws, "alice", &["switch", "main"]);
            let err = env.fails(&ws, "alice", &["push"]);
            assert!(err.contains("your changes are on revision 1"), "{err}");
        }
        publish_mine(&env, &ws, "feature");
    }
}

#[test]
fn a_branch_with_a_map_of_another_line_is_refused_until_the_map_is_put_back() {
    for (from, command) in [
        ("--detach", &["switch", "--detach", "origin/main"][..]),
        ("-c", &["switch", "-c", "other", "origin/main"][..]),
        ("-c", &["merge", "origin/main"][..]),
        ("-c", &["rebase", "origin/main"][..]),
    ] {
        let (env, ws) = map_on_two_lines();
        // Both branches of the server got this one on their own, and the one here has none.
        env.ok(&ws, "alice", &["update", NEW_MAP]);
        // Neither follows a branch of the server.
        match from {
            "-c" => {
                env.ok(&ws, "alice", &["switch", "-c", "work", "main"]);
                commit(&env, &ws, "w.txt", "w\n");
            }
            _ => drop(env.ok(&ws, "alice", &["switch", "--detach", "HEAD"])),
        }
        env.ok(&ws, "alice", &["fetch"]);
        let folder = ws.join("Content");
        let err = refused(&env, &folder, command);
        assert_eq!(read(&ws, MAP), "on feature", "{command:?}");
        assert_eq!(read(&ws, NEW_MAP), "on feature", "{command:?}");
        let named = err.lines().filter_map(|l| l.trim().strip_prefix("pyn "));
        let named: Vec<&str> = named.filter(|l| l.starts_with("update ")).collect();
        assert_eq!(named.len(), 2, "{err}");
        for command in named {
            let words = command.splitn(4, ' ').map(|w| w.trim_matches('\''));
            env.ok(&folder, "alice", &words.collect::<Vec<_>>());
        }
        assert_eq!(map_status(&env, &ws), (1, false), "{command:?}");
        assert!(!ws.join(NEW_MAP).exists(), "{command:?}");
        env.ok(&ws, "alice", command);
        assert_eq!(read(&ws, MAP), "on main", "{command:?}");
        assert_eq!(read(&ws, NEW_MAP), "on main", "{command:?}");
        assert_eq!(map_status(&env, &ws), (2, false), "{command:?}");
    }
}

#[test]
fn a_commit_on_a_taken_map_stays_made_on_that_revision_after_a_switch() {
    let (env, ws) = taken_map(false);
    commit(&env, &ws, MAP, "bob, then alice");
    env.ok(&ws, "alice", &["switch", "--detach", "HEAD~1"]);
    env.ok(&ws, "alice", &["switch", "main"]);
    assert_eq!(read(&ws, MAP), "bob, then alice");
    assert_eq!(map_status(&env, &ws), (2, false));
    env.ok(&ws, "alice", &["lock", MAP]);
    env.ok(&ws, "alice", &["unlock", MAP]);
    env.ok(&ws, "alice", &["lock", MAP]);
    env.ok(&ws, "alice", &["pull", "--no-rebase"]);
    env.ok(&ws, "alice", &["push"]);
}

#[test]
fn a_commit_on_a_taken_file_stays_made_on_that_revision_where_the_branch_has_it_shared() {
    let path = "map.bin";
    let rules = |more: &str| {
        format!("[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\"{more}]\n")
    };
    let env = start();
    env.seed("alice", ".pyn/pyn.toml", &rules(""), None);
    env.seed("bob", path, "first", None);
    env.seed("alice", "Source/a.cpp", "one\n", None);
    let ws = clone_with(&env, "ws", &[]);
    let seed = env.dir("seed");
    env.ok(&seed, "alice", &["lock", ".pyn/pyn.toml"]);
    env.seed("alice", ".pyn/pyn.toml", &rules(", \"map.bin\""), Some(1));
    let bob = clone_with(&env, "bob", &[]);
    env.ok(&bob, "alice", &["lock", path]);
    commit(&env, &bob, path, "bob");
    // Only a shared file that is behind keeps a lock from moving the branch to the server's last commit.
    commit(&env, &bob, "Source/a.cpp", "from bob\n");
    env.ok(&bob, "alice", &["push"]);

    env.ok(&ws, "alice", &["lock", path]);
    assert_eq!(read(&ws, path), "bob");
    commit(&env, &ws, path, "bob, then alice");
    let below = |file: &str| env.ok(&ws, "alice", &["show", &format!("HEAD~1:{file}")]);
    assert_eq!(below(path), "first", "her branch stayed behind");
    assert_eq!(below(".pyn/pyn.toml"), rules(""), "with its older policy");
    env.ok(&ws, "alice", &["switch", "--detach", "HEAD~1"]);
    assert_eq!(read(&ws, path), "first");
    env.ok(&ws, "alice", &["switch", "main"]);
    assert_eq!(read(&ws, path), "bob, then alice");
    env.ok(&ws, "alice", &["unlock", path]);
    env.ok(&ws, "alice", &["lock", path]);
    env.ok(&ws, "alice", &["pull", "--no-rebase"]);
    env.ok(&ws, "alice", &["push"]);
    let fresh = clone_with(&env, "check", &[]);
    assert_eq!(read(&fresh, path), "bob, then alice");
    assert_eq!(read(&fresh, "Source/a.cpp"), "from bob\n");
}

#[test]
fn a_hard_reset_drops_the_edit_of_a_taken_map_and_keeps_the_map() {
    let walk = |local: bool, work: &str, to: &str| {
        let case = format!("local commit {local}, {work}, to {to}");
        let (env, ws) = taken_map(local);
        // The branch does not have this one at all.
        env.seed("bob", NEW_MAP, "new", None);
        env.ok(&ws, "alice", &["update", NEW_MAP]);
        write(&ws, NEW_MAP, "dropped");
        match work {
            "committed" => commit(&env, &ws, MAP, "dropped"),
            "deleted" => {
                env.ok(&ws, "alice", &["rm", MAP]);
                env.ok(&ws, "alice", &["commit", "-m", "gone"]);
            }
            _ => write(&ws, MAP, "dropped"),
        }
        if work == "staged" {
            env.ok(&ws, "alice", &["add", MAP]);
        }
        env.ok(&ws, "alice", &["reset", "--hard", "--yes", to]);
        assert_eq!(read(&ws, MAP), "bob", "{case}");
        assert_eq!(read(&ws, NEW_MAP), "new", "{case}");
        assert_eq!(map_status(&env, &ws), (2, false), "{case}");

        env.ok(&ws, "alice", &["pull", "--no-rebase"]);
        assert_eq!(read(&ws, MAP), "bob", "{case}");
        commit(&env, &ws, MAP, "bob, then alice");
        env.ok(&ws, "alice", &["push"]);
        let fresh = clone_with(&env, "check", &[]);
        assert_eq!(read(&fresh, MAP), "bob, then alice", "{case}");
        assert_eq!(read(&fresh, "Source/a.cpp"), "from bob\n", "{case}");
    };
    std::thread::scope(|scope| {
        for local in [false, true] {
            for work in ["edited", "staged"] {
                scope.spawn(move || walk(local, work, "HEAD"));
            }
            for work in ["committed", "deleted"] {
                scope.spawn(move || walk(local, work, "HEAD~1"));
            }
        }
        scope.spawn(move || walk(true, "edited", "HEAD~1"));
    });
}

#[test]
fn a_commit_on_a_taken_map_that_is_reset_stays_an_edit_of_that_revision() {
    let walk = |local: bool, how: &str| {
        let case = format!("local commit {local}, {how}");
        let (env, ws) = taken_map(local);
        commit(&env, &ws, MAP, "bob, then alice");
        env.ok(&ws, "alice", &["reset", how, "HEAD~1"]);
        assert_eq!(read(&ws, MAP), "bob, then alice", "{case}");
        // A pull wants staged changes committed first.
        if how == "--mixed" {
            env.ok(&ws, "alice", &["pull", "--no-rebase"]);
            assert_eq!(read(&ws, MAP), "bob, then alice", "{case}");
        }
        env.ok(&ws, "alice", &["commit", "-am", "again"]);
        env.ok(&ws, "alice", &["pull", "--no-rebase"]);
        env.ok(&ws, "alice", &["push"]);
        let fresh = clone_with(&env, "check", &[]);
        assert_eq!(read(&fresh, MAP), "bob, then alice", "{case}");
        assert_eq!(read(&fresh, "Source/a.cpp"), "from bob\n", "{case}");
    };
    std::thread::scope(|scope| {
        for local in [false, true] {
            for how in ["--mixed", "--soft"] {
                scope.spawn(move || walk(local, how));
            }
        }
    });
}

#[test]
fn an_edit_of_the_older_map_stays_one_when_the_merge_that_kept_it_and_its_commit_are_reset() {
    for how in ["--mixed", "--soft"] {
        let (env, ws) = taken_map(true);
        env.ok(&ws, "alice", &["update", "--revision", "HEAD~1", MAP]);
        commit(&env, &ws, MAP, "first, then alice");
        refused(&env, &ws, &["pull", "--no-rebase"]);
        env.ok(&ws, "alice", &["checkout", "--ours", "--", MAP]);
        env.ok(&ws, "alice", &["add", MAP]);
        env.ok(&ws, "alice", &["commit", "-m", "merge"]);
        for _ in ["the merge", "her commit"] {
            env.ok(&ws, "alice", &["reset", how, "HEAD~1"]);
        }
        assert_eq!(read(&ws, MAP), "first, then alice", "{how}");
        env.ok(&ws, "alice", &["commit", "-am", "again"]);
        let err = refused(&env, &ws, &["pull", "--no-rebase"]);
        let conflict = format!("CONFLICT (exclusive): {MAP}");
        assert!(err.contains(&conflict), "{how}: {err}");
        env.ok(&ws, "alice", &["pull", "--abort"]);
        env.fails(&ws, "alice", &["push"]);
        let fresh = clone_with(&env, "check", &[]);
        assert_eq!(read(&fresh, MAP), "bob", "{how}");
    }
}

#[test]
fn a_side_kept_in_a_merge_is_published_as_one_commit_after_a_reset_to_the_server() {
    let walk = |older: bool, then: &str, how: &str| {
        let case = format!("made on an older map {older}, {then}, {how}");
        // Her map is made on one before the server's, or on one of another branch.
        let ((env, ws), theirs) = match older {
            true => (taken_map(true), "bob"),
            false => (map_on_two_lines(), "on main"),
        };
        match older {
            true => env.ok(&ws, "alice", &["update", "--revision", "HEAD~1", MAP]),
            false => env.ok(&ws, "alice", &["switch", "main"]),
        };
        commit(&env, &ws, MAP, "mine");
        refused(&env, &ws, &["pull", "--no-rebase"]);
        env.ok(&ws, "alice", &["checkout", "--ours", "--", MAP]);
        env.ok(&ws, "alice", &["add", MAP]);
        env.ok(&ws, "alice", &["lock", MAP]);
        env.ok(&ws, "alice", &["commit", "-m", "merge"]);
        let mut text = "mine";
        match then {
            "amended" => drop(env.ok(&ws, "alice", &["commit", "--amend", "-m", "again"])),
            "edited" => {
                text = "mine, and more";
                commit(&env, &ws, MAP, text);
            }
            "left and back" => {
                env.ok(&ws, "alice", &["switch", "--detach", "HEAD~1"]);
                env.ok(&ws, "alice", &["switch", "main"]);
                assert_eq!(map_status(&env, &ws), (2, false), "{case}");
            }
            _ => {}
        }
        env.ok(&ws, "alice", &["reset", how, "--yes", "origin/main"]);
        if how == "--hard" {
            assert_eq!(read(&ws, MAP), theirs, "{case}");
            write(&ws, MAP, text);
        }
        assert_eq!(read(&ws, MAP), text, "{case}");
        env.ok(&ws, "alice", &["commit", "-am", "one"]);
        env.ok(&ws, "alice", &["push"]);
        let fresh = clone_with(&env, "check", &[]);
        assert_eq!(read(&fresh, MAP), text, "{case}");
    };
    std::thread::scope(|scope| {
        for older in [true, false] {
            for how in ["--soft", "--mixed", "--hard"] {
                scope.spawn(move || walk(older, "concluded", how));
            }
            for then in ["amended", "edited", "left and back"] {
                scope.spawn(move || walk(older, then, "--soft"));
            }
        }
    });
}

#[test]
fn a_deletion_of_the_older_map_that_a_soft_reset_leaves_staged_is_refused_on_the_newer_one() {
    let (env, ws) = taken_map(true);
    env.ok(&ws, "alice", &["update", "--revision", "HEAD~1", MAP]);
    env.ok(&ws, "alice", &["rm", MAP]);
    env.ok(&ws, "alice", &["commit", "-m", "gone"]);
    env.ok(&ws, "alice", &["fetch"]);
    env.ok(&ws, "alice", &["reset", "--soft", "origin/main"]);
    let err = env.fails(&ws, "alice", &["commit", "-m", "gone"]);
    assert!(err.contains(MAP), "{err}");
    assert_eq!(read(&clone_with(&env, "check", &[]), MAP), "bob");
}

#[test]
fn a_lock_taken_while_a_pull_is_stopped_outlives_its_end() {
    for end in [&["pull", "--abort"][..], &["commit", "-m", "merge"][..]] {
        let env = start();
        env.seed("alice", "Source/a.cpp", "one\n", None);
        env.seed("bob", MAP, "first", None);
        let ws = clone_with(&env, "ws", &[]);
        commit(&env, &ws, "Source/a.cpp", "from here\n");
        env.seed("bob", "Source/a.cpp", "from bob\n", Some(1));
        refused(&env, &ws, &["pull", "--no-rebase"]);
        env.seed("bob", MAP, "bob", Some(1));
        env.ok(&ws, "alice", &["lock", MAP]);
        assert_eq!(read(&ws, MAP), "bob");
        if end[0] == "commit" {
            write(&ws, "Source/a.cpp", "both\n");
            env.ok(&ws, "alice", &["add", "Source/a.cpp"]);
        }
        env.ok(&ws, "alice", end);
        assert_eq!(read(&ws, MAP), "bob", "{end:?}");
        assert_eq!(map_status(&env, &ws), (2, false), "{end:?}");
    }
}

/// Runs the commands a refusal names for a file whose content the person has copied aside.
fn put_back(env: &Env, ws: &Path, err: &str, path: &str) {
    if err.contains("restore --staged") {
        env.ok(ws, "alice", &["restore", "--staged", path]);
    }
    if err.contains("checkout --yes") {
        env.ok(ws, "alice", &["checkout", "--yes", "--", path]);
    } else {
        assert!(err.contains("move it away"), "{err}");
        std::fs::remove_file(ws.join(path)).unwrap();
    }
}

#[test]
fn the_commands_a_refusal_names_get_the_person_out() {
    for extra in MODES {
        for (path, how) in [
            ("Source/a.cpp", "edited"),
            ("Source/a.cpp", "staged"),
            ("u.txt", "staged"),
            ("u.txt", "untracked"),
        ] {
            let (env, ws) = seeded(extra);
            let base = (path != "u.txt").then_some(1);
            env.seed("bob", path, "bob\n", base);
            write(&ws, path, "mine\n");
            if how == "staged" {
                env.ok(&ws, "alice", &["add", path]);
            }
            let err = refused(&env, &ws, &["update"]);
            put_back(&env, &ws, &err, path);
            env.ok(&ws, "alice", &["update"]);
            assert_eq!(read(&ws, path), "bob\n", "{extra:?} {path} {how}");
        }
    }
    // Nobody can choose a side of a map that somebody else has locked, or that is gone.
    for deleted in [false, true] {
        for staged in [false, true] {
            let env = start();
            env.seed("alice", "Source/a.cpp", "one\n", None);
            env.seed("bob", MAP, "first", None);
            let ws = clone_with(&env, "ws", &[]);
            let other = clone_with(&env, "other", &[]);
            env.ok(&other, "bob", &["lock", MAP]);
            if deleted {
                env.ok(&other, "bob", &["rm", MAP]);
                env.ok(&other, "bob", &["commit", "-m", "gone"]);
            } else {
                write(&other, MAP, "bob");
                env.ok(&other, "bob", &["commit", "-a", "-m", "map"]);
            }
            env.ok(&other, "bob", &["push"]);
            if !deleted {
                env.ok(&other, "bob", &["lock", MAP]);
            }
            write(&ws, MAP, "mine");
            if staged {
                env.ok(&ws, "alice", &["add", MAP]);
                env.fails(&ws, "alice", &["pull"]);
                env.ok(&ws, "alice", &["restore", "--staged", MAP]);
            }
            let err = refused(&env, &ws, &["pull"]);
            put_back(&env, &ws, &err, MAP);
            env.ok(&ws, "alice", &["pull"]);
            assert_eq!(ws.join(MAP).exists(), !deleted);
            if !deleted {
                assert_eq!(read(&ws, MAP), "bob");
            }
        }
    }
}

#[test]
fn a_map_of_another_branch_that_is_locked_here_does_not_come_back_after_its_deletion_unasked() {
    for (how, work) in [
        ("--no-rebase", "untouched"),
        ("--no-rebase", "edited"),
        ("--rebase", "untouched"),
    ] {
        for local in [false, true] {
            let case = format!("{how}, {work}, local commit {local}");
            let env = start();
            env.seed("alice", "Source/b.cpp", "bee\n", None);
            env.seed("bob", MAP, "first", None);
            let bob = clone_with(&env, "bob", &[]);
            env.ok(&bob, "alice", &["switch", "-c", "feature"]);
            commit(&env, &bob, "f.txt", "feature\n");
            env.ok(&bob, "alice", &["push", "-u", "origin", "feature"]);
            let ws = clone_with(&env, "ws", &[]);
            env.ok(&ws, "alice", &["switch", "feature"]);
            env.ok(&bob, "alice", &["switch", "main"]);
            env.ok(&bob, "alice", &["lock", MAP]);
            env.ok(&bob, "alice", &["rm", MAP]);
            env.ok(&bob, "alice", &["commit", "-m", "gone"]);
            env.ok(&bob, "alice", &["push"]);
            env.ok(&bob, "alice", &["switch", "feature"]);
            env.ok(&bob, "alice", &["lock", MAP]);
            commit(&env, &bob, MAP, "on feature");
            commit(&env, &bob, "f.txt", "more\n");
            env.ok(&bob, "alice", &["push"]);
            env.ok(&ws, "alice", &["lock", MAP]);
            env.ok(&ws, "alice", &["switch", "main"]);
            if local {
                commit(&env, &ws, "Source/b.cpp", "local\n");
            }
            let text = match work {
                "edited" => "mine",
                _ => "on feature",
            };
            write(&ws, MAP, text);
            let mut err = refused(&env, &ws, &["pull", how]);
            assert_eq!(read(&ws, MAP), text, "{case}");
            if work == "edited" {
                put_back(&env, &ws, &err, MAP);
                err = refused(&env, &ws, &["pull", how]);
            }
            let named = err
                .lines()
                .find_map(|l| l.trim().strip_prefix("pyn update "));
            let mut back = vec!["update"];
            back.extend(named.unwrap().split(' '));
            env.ok(&ws, "alice", &back);
            env.ok(&ws, "alice", &["pull", how]);
            assert!(!ws.join(MAP).exists(), "{case}");
        }
    }
}

#[test]
fn a_merge_that_stops_half_written_says_how_to_take_it_back() {
    let (env, ws) = seeded_on(start_without_shared_numbers(), &["--no-local-store"]);
    env.ok(&ws, "alice", &["switch", "-c", "feature"]);
    write(&ws, "Source/a.cpp", "theirs\n");
    write(&ws, "Source/new.txt", "new\n");
    write(&ws, "z.txt", "last\n");
    let all = ["Source/a.cpp", "Source/new.txt", "z.txt"];
    let mut args = vec!["commit"];
    args.extend(all);
    args.extend(["-m", "theirs"]);
    env.ok(&ws, "alice", &args);
    env.ok(&ws, "alice", &["switch", "main"]);
    write(&ws, "Source/b.cpp", "here\n");
    env.ok(&ws, "alice", &["commit", "Source/b.cpp", "-m", "here"]);
    env.front.hold("/objects/");
    let child = env.spawn(&ws, "alice", &["merge", "--no-commit", "feature"]);
    env.front.wait_held();
    write(&ws, "z.txt", "mine\n");
    env.front.let_go();
    let out = child.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains("checkout --yes --") && err.contains("delete these"),
        "{err}"
    );
    env.ok(&ws, "alice", &["checkout", "--yes", "--", "Source/a.cpp"]);
    std::fs::remove_file(ws.join("Source/new.txt")).unwrap();
    std::fs::remove_file(ws.join("z.txt")).unwrap();
    assert_eq!(env.ok(&ws, "alice", &["status", "--porcelain"]), "");
    env.ok(&ws, "alice", &["merge", "--no-commit", "feature"]);
    assert_eq!(read(&ws, "z.txt"), "last\n");
}

/// Alice's workspace on feature with five maps that her locks brought in, and as many branches as asked for beside it.
/// Each map has revision 2 on main and 3 on feature, both made on the first.
fn many_maps(branches: usize) -> (Env, PathBuf, Vec<String>) {
    let maps: Vec<String> = (1..=5)
        .map(|n| format!("Content/m[{n}],{{x}}.umap"))
        .collect();
    let env = start();
    env.seed("alice", "Source/a.cpp", "one\n", None);
    let bob = clone_with(&env, "bob", &[]);
    // A name with pattern characters is locked only once its file exists.
    for map in &maps {
        write(&bob, map, "first");
        env.ok(&bob, "alice", &["lock", map]);
        env.ok(&bob, "alice", &["add", map]);
        env.ok(&bob, "alice", &["commit", "-m", "seed"]);
        env.ok(&bob, "alice", &["push"]);
    }
    for n in 0..branches {
        let name = format!("b{n:02}");
        env.ok(&bob, "alice", &["switch", "-c", &name, "main"]);
        commit(&env, &bob, &name, "n\n");
        env.ok(&bob, "alice", &["push", "-u", "origin", &name]);
    }
    env.ok(&bob, "alice", &["switch", "-c", "feature", "main"]);
    commit(&env, &bob, "f.txt", "feature\n");
    env.ok(&bob, "alice", &["push", "-u", "origin", "feature"]);
    let ws = clone_with(&env, "ws", &[]);
    env.ok(&ws, "alice", &["switch", "feature"]);
    let mut lock = vec!["lock"];
    lock.extend(maps.iter().map(String::as_str));
    for branch in ["main", "feature"] {
        env.ok(&bob, "alice", &["switch", branch]);
        env.ok(&bob, "alice", &lock);
        for map in &maps {
            commit(&env, &bob, map, &format!("on {branch}"));
        }
        env.ok(&bob, "alice", &["push"]);
    }
    env.ok(&ws, "alice", &["fetch"]);
    env.take_requests();
    env.ok(&ws, "alice", &lock);
    let asked = env.take_requests();
    let histories = asked.iter().filter(|r| r.ends_with("/history")).count();
    assert_eq!(histories, maps.len(), "only for the commit a lock names");
    (env, ws, maps)
}

#[test]
fn taken_files_add_no_request_however_many_there_are_and_whatever_the_branches() {
    let walk = |branches: usize, damaged: bool| {
        let (env, ws, maps) = many_maps(branches);
        // How often the command asked for a history.
        let asked = |args: &[&str]| {
            if damaged {
                write(&ws, ".pyn/local_only/state/lines.json", "{\"repo");
            }
            env.take_requests();
            env.ok(&ws, "alice", args);
            let all = env.take_requests();
            all.iter().filter(|r| r.ends_with("/history")).count()
        };
        // Whether one more is needed than when the answers are at hand.
        let once = usize::from(damaged);
        let case = format!("{branches} branches, damaged {damaged}");
        env.ok(&ws, "alice", &["switch", "main"]);
        assert_eq!(asked(&["status"]), once, "{case}");
        let text = env.ok(&ws, "alice", &["status"]);
        assert_eq!(text.matches("behind (head r2)").count(), 5, "{text}");
        write(&ws, "Source/a.cpp", "here\n");
        assert_eq!(asked(&["commit", "-am", "shared"]), 0, "{case}");
        assert_eq!(asked(&["pull", "--no-rebase"]), once, "{case}");
        assert_eq!(read(&ws, &maps[0]), "on main");
        assert_eq!(asked(&["push"]), 0, "{case}");

        env.ok(&ws, "alice", &["switch", "feature"]);
        let mut update = vec!["update"];
        update.extend(maps.iter().map(String::as_str));
        assert!(asked(&update) <= 1, "{case}");
        for map in &maps {
            write(&ws, map, "mine");
        }
        assert_eq!(asked(&["commit", "-am", "maps"]), once, "{case}");
        env.ok(&ws, "alice", &["pull", "--no-rebase"]);
        assert_eq!(asked(&["push"]), once, "{case}");
    };
    std::thread::scope(|scope| {
        for (branches, damaged) in [(0, false), (12, false), (12, true)] {
            scope.spawn(move || walk(branches, damaged));
        }
    });
}

#[test]
fn a_merge_that_kept_the_other_map_does_not_make_the_older_one_build_on_it() {
    for fetched in [false, true] {
        let (env, ws) = map_on_two_lines();
        let bob = env.dir("bob");
        env.ok(&bob, "alice", &["switch", "feature"]);
        refused(&env, &bob, &["merge", "main"]);
        for path in [MAP, NEW_MAP, "Source/a.cpp"] {
            write(&bob, path, "on feature");
            env.ok(&bob, "alice", &["add", path]);
        }
        env.ok(&bob, "alice", &["lock", NEW_MAP]);
        env.ok(&bob, "alice", &["commit", "-m", "merge"]);
        env.ok(&bob, "alice", &["push"]);
        if fetched {
            env.ok(&ws, "alice", &["fetch"]);
        }
        std::fs::remove_file(ws.join(".pyn/local_only/state/lines.json")).unwrap();
        env.ok(&ws, "alice", &["switch", "main"]);
        let status = env.ok(&ws, "alice", &["status"]);
        let map = status.lines().find(|l| l.ends_with(MAP));
        let behind = map.is_some_and(|l| l.contains("behind (head r2)"));
        assert!(behind, "{fetched}: {status}");
    }
}

fn blob(text: &str) -> String {
    let kind = pyn_object::Kind::Blob;
    let id = pyn_object::hash_object(pyn_object::Algorithm::Sha256, kind, text.as_bytes());
    id.unwrap().to_hex()
}

/// Alice's workspace from before the server was restored from a backup: it records the map at `revision` and knows which
/// ones that builds on. Bob's map got number 2 again since, and she holds the lock.
fn restored_server(revision: u64) -> (Env, PathBuf) {
    let (env, ws) = taken_map(false);
    let state = ws.join(".pyn/local_only/state");
    let (files, lines) = (state.join("files.toml"), state.join("lines.json"));
    let mut records: toml::Table = read(&state, "files.toml").parse().unwrap();
    records["files"][MAP]["revision"] = (revision as i64).into();
    records["files"][MAP]["hash"] = blob("lost").into();
    std::fs::write(files, records.to_string()).unwrap();
    let mut cache: serde_json::Value = serde_json::from_str(&read(&state, "lines.json")).unwrap();
    let mut line = cache["files"][MAP]["2"].take();
    line["upto"]["2"] = blob("lost too").into();
    line["upto"][revision.to_string()] = blob("lost").into();
    line["content"] = blob("lost").into();
    cache["files"][MAP] = serde_json::json!({ revision.to_string(): line });
    std::fs::write(lines, cache.to_string()).unwrap();
    write(&ws, MAP, "lost");
    (env, ws)
}

#[test]
fn a_map_whose_number_a_restored_server_gave_out_again_is_not_replaced_unasked() {
    let walk = |revision: u64, how: &str, work: &str| {
        let case = format!("r{revision}, {how}, {work}");
        let (env, ws) = restored_server(revision);
        if revision > 2 {
            let status = env.ok(&ws, "alice", &["status"]);
            assert!(status.contains("behind (head r2)"), "{case}: {status}");
        }
        match work {
            "edited" => write(&ws, MAP, "mine"),
            "committed" => commit(&env, &ws, MAP, "mine"),
            _ => {}
        }
        if work == "untouched" {
            env.ok(&ws, "alice", &["pull", how]);
            assert_eq!(read(&ws, MAP), "bob", "{case}");
            // The number is the server's again, so an edit of it is one of Bob's map.
            commit(&env, &ws, MAP, "bob, then mine");
            env.ok(&ws, "alice", &["push"]);
            return;
        }
        let out = env.run(&ws, "alice", &["pull", how]);
        assert!(!out.status.success(), "{case}");
        if work == "committed" {
            env.ok(&ws, "alice", &["pull", "--abort"]);
        }
        assert_eq!(read(&ws, MAP), "mine", "{case}");
        env.run(&ws, "alice", &["commit", "-am", "mine"]);
        env.run(&ws, "alice", &["push"]);
        assert_eq!(read(&clone_with(&env, "check", &[]), MAP), "bob", "{case}");
    };
    std::thread::scope(|scope| {
        for revision in [2, 3] {
            for how in ["--no-rebase", "--rebase"] {
                for work in ["untouched", "edited", "committed"] {
                    scope.spawn(move || walk(revision, how, work));
                }
            }
        }
    });
}

#[test]
fn a_commit_made_on_a_lost_map_does_not_replace_the_new_one_once_another_branch_has_it() {
    let walk = |first: &[&str], how: &str| {
        let case = format!("{first:?}, {how}");
        let (env, ws) = restored_server(2);
        env.ok(&ws, "alice", &["switch", "-c", "backup"]);
        commit(&env, &ws, MAP, "mine");
        env.ok(&ws, "alice", &["switch", "main"]);
        // Nothing is edited here, so this may bring Bob's map. It has the number of the lost one that hers was made on.
        env.ok(&ws, "alice", first);
        assert_eq!(read(&ws, MAP), "bob", "{case}");
        if first[0] == "lock" {
            // The branch does not have Bob's map yet, and hers does not build on it, so it stays until the branch does.
            let out = env.run(&ws, "alice", &["switch", "backup"]);
            assert!(!out.status.success(), "{case}");
            assert_eq!(read(&ws, MAP), "bob", "{case}");
            env.ok(&ws, "alice", &["pull", "--no-rebase"]);
        }

        env.ok(&ws, "alice", &["switch", "backup"]);
        assert_eq!(read(&ws, MAP), "mine", "{case}");
        let upstream = "--set-upstream-to=origin/main";
        env.ok(&ws, "alice", &["branch", upstream, "backup"]);
        let out = env.run(&ws, "alice", &["pull", how]);
        assert!(!out.status.success(), "{case}");
        env.ok(&ws, "alice", &["pull", "--abort"]);
        assert_eq!(read(&ws, MAP), "mine", "{case}");
        let out = env.run(&ws, "alice", &["push"]);
        assert!(!out.status.success(), "{case}");
        assert_eq!(read(&clone_with(&env, "check", &[]), MAP), "bob", "{case}");
    };
    std::thread::scope(|scope| {
        for first in [&["pull", "--no-rebase"][..], &["lock", MAP]] {
            for how in ["--no-rebase", "--rebase"] {
                scope.spawn(move || walk(first, how));
            }
        }
    });
}

#[test]
fn a_commit_made_on_the_new_map_of_a_number_given_out_again_can_be_pushed() {
    let (env, ws) = restored_server(2);
    env.ok(&ws, "alice", &["switch", "-c", "backup"]);
    commit(&env, &ws, MAP, "mine");
    env.ok(&ws, "alice", &["switch", "main"]);
    env.ok(&ws, "alice", &["fetch"]);
    env.ok(&ws, "alice", &["switch", "-c", "newer", "origin/main"]);
    assert_eq!(read(&ws, MAP), "bob");
    commit(&env, &ws, MAP, "bob, then mine");
    env.ok(&ws, "alice", &["switch", "main"]);
    env.ok(&ws, "alice", &["pull", "--no-rebase"]);

    env.ok(&ws, "alice", &["switch", "newer"]);
    let upstream = "--set-upstream-to=origin/main";
    env.ok(&ws, "alice", &["branch", upstream, "newer"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(read(&clone_with(&env, "check", &[]), MAP), "bob, then mine");
}

#[test]
fn the_side_a_pull_asks_for_is_kept_when_a_restored_server_gave_the_number_out_again() {
    let walk = |revision: u64, side: &str, staged: bool| {
        let case = format!("r{revision}, {side}, staged {staged}");
        let (env, ws) = restored_server(revision);
        write(&ws, MAP, "mine");
        let err = refused(&env, &ws, &["pull", "--no-rebase"]);
        assert!(
            err.contains(&format!("pyn lock {side} <path>")),
            "{case}: {err}"
        );
        if staged {
            env.ok(&ws, "alice", &["add", MAP]);
        }
        let out = env.ok(&ws, "alice", &["lock", side, MAP]);
        let keeps_mine = side == "--keep-mine";
        let text = if keeps_mine {
            assert!(out.contains("kept your changes"), "{case}: {out}");
            assert_eq!(read(&ws, MAP), "mine", "{case}");
            "mine"
        } else {
            let aside = format!("{MAP}.mine");
            assert!(out.contains(&aside), "{case}: {out}");
            assert_eq!(read(&ws, &aside), "mine", "{case}");
            assert_eq!(read(&ws, MAP), "bob", "{case}");
            "bob, then mine"
        };
        // A pull wants staged changes committed first.
        let commit_first = staged && keeps_mine;
        if !commit_first {
            env.ok(&ws, "alice", &["pull", "--no-rebase"]);
        }
        write(&ws, MAP, text);
        env.ok(&ws, "alice", &["commit", "-am", "chosen"]);
        if commit_first {
            env.ok(&ws, "alice", &["pull", "--no-rebase"]);
        }
        env.ok(&ws, "alice", &["push"]);
        let fresh = clone_with(&env, "check", &[]);
        assert_eq!(read(&fresh, MAP), text, "{case}");
        assert_eq!(read(&fresh, "Source/a.cpp"), "from bob\n", "{case}");
    };
    std::thread::scope(|scope| {
        for revision in [2, 3] {
            for side in ["--keep-mine", "--take-theirs"] {
                for staged in [false, true] {
                    scope.spawn(move || walk(revision, side, staged));
                }
            }
        }
    });
}

#[test]
fn a_plain_lock_on_a_number_given_out_again_refuses_the_edit_until_a_side_is_kept() {
    let (env, ws) = restored_server(2);
    write(&ws, MAP, "mine");
    for time in ["first", "again"] {
        let out = env.ok(&ws, "alice", &["lock", MAP]);
        assert!(
            out.contains("--keep-mine") && out.contains("--take-theirs"),
            "{time}: {out}"
        );
        assert_eq!(read(&ws, MAP), "mine", "{time}");
        let status = env.ok(&ws, "alice", &["status"]);
        assert!(status.contains("needs resolve"), "{time}: {status}");
        let err = env.fails(&ws, "alice", &["commit", "-am", "mine"]);
        assert!(err.contains("--keep-mine"), "{time}: {err}");
        refused(&env, &ws, &["pull", "--no-rebase"]);
    }
    assert_eq!(read(&clone_with(&env, "before", &[]), MAP), "bob");
    env.ok(&ws, "alice", &["lock", "--keep-mine", MAP]);
    env.ok(&ws, "alice", &["pull", "--no-rebase"]);
    env.ok(&ws, "alice", &["commit", "-am", "mine"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(read(&clone_with(&env, "check", &[]), MAP), "mine");
}

#[test]
fn a_staged_edit_of_a_number_given_out_again_stays_refused_when_the_mark_is_deleted() {
    let (env, ws) = restored_server(2);
    write(&ws, MAP, "mine");
    env.ok(&ws, "alice", &["add", MAP]);
    env.ok(&ws, "alice", &["lock", MAP]);
    // As the message for a damaged one tells the person to do.
    std::fs::remove_file(ws.join(".pyn/local_only/state/needs_resolve.toml")).unwrap();
    let err = env.fails(&ws, "alice", &["commit", "-m", "mine"]);
    assert!(err.contains("--keep-mine"), "{err}");
    assert_eq!(read(&ws, MAP), "mine");
}

#[test]
fn a_plain_lock_brings_the_new_map_of_a_number_given_out_again_over_an_unedited_one() {
    let (env, ws) = restored_server(2);
    env.ok(&ws, "alice", &["lock", MAP]);
    assert_eq!(read(&ws, MAP), "bob");
    commit(&env, &ws, MAP, "bob, then mine");
    env.ok(&ws, "alice", &["pull", "--no-rebase"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(read(&clone_with(&env, "check", &[]), MAP), "bob, then mine");
}

#[test]
fn an_edit_of_the_content_the_server_has_is_locked_with_no_side_to_choose() {
    for committed in [false, true] {
        let (env, ws) = taken_map(false);
        if committed {
            commit(&env, &ws, MAP, "bob, then alice");
        }
        write(&ws, MAP, "mine");
        for flag in [None, Some("--keep-mine"), Some("--take-theirs")] {
            let mut args = vec!["lock", MAP];
            args.extend(flag);
            let out = env.ok(&ws, "alice", &args);
            assert!(out.contains("locked"), "{committed}, {flag:?}: {out}");
            assert!(
                !out.contains("--keep-mine") && !out.contains("kept") && !out.contains(".mine"),
                "{committed}, {flag:?}: {out}"
            );
            assert_eq!(read(&ws, MAP), "mine", "{committed}, {flag:?}");
        }
    }
}
