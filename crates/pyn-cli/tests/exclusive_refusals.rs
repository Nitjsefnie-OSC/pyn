//! Refusals on exclusive paths in a workspace of a pyn server: `commit`, `push`, `restore`, `switch`, `checkout --` and
//! `merge` without the lock, with another user's lock, and after a lease lapses. Exit codes and messages are asserted.

#![cfg(unix)]

use crate::common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{Duration, Utc};
use common::{Env, REPO, start, start_empty, start_with_clock};
use pyn_core::ManualClock;

const MAP: &str = "Content/m.umap";

fn clone_with(env: &Env, name: &str, extra: &[&str]) -> PathBuf {
    let ws = env.dir(name);
    let source = env.source(REPO);
    let mut args = vec!["clone"];
    args.extend(extra);
    args.extend([source.as_str(), ws.to_str().unwrap()]);
    env.ok(&env.dir("home"), "alice", &args);
    pyn_git::canonicalize(&ws).unwrap()
}

fn write(ws: &Path, path: &str, text: &str) {
    let file = ws.join(path);
    if file.exists() {
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    std::fs::write(file, text).unwrap();
}

fn read(ws: &Path, path: &str) -> String {
    std::fs::read_to_string(ws.join(path)).unwrap()
}

fn read_only(ws: &Path, path: &str) -> bool {
    std::fs::metadata(ws.join(path))
        .unwrap()
        .permissions()
        .mode()
        & 0o222
        == 0
}

/// Runs a command that must fail and returns its exit code and standard error.
fn refused(env: &Env, ws: &Path, user: &str, args: &[&str]) -> (i32, String) {
    let out = env.run(ws, user, args);
    assert!(!out.status.success(), "pyn {args:?} should have failed");
    (
        out.status.code().unwrap(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// A server with the map at r1 and r2, and a workspace with the map edited and no lock held.
fn edited_unlocked() -> (Env, PathBuf) {
    let env = start();
    env.seed("alice", MAP, "map one", None);
    env.seed("alice", MAP, "map two", Some(1));
    env.seed("alice", "Source/a.cpp", "one", None);
    let ws = clone_with(&env, "ws", &["--no-local-store"]);
    write(&ws, MAP, "map edited");
    (env, ws)
}

#[test]
fn commit_with_nothing_staged_is_refused_even_when_an_unlocked_exclusive_file_is_edited() {
    let (env, ws) = edited_unlocked();
    let (code, err) = refused(&env, &ws, "alice", &["commit", "-m", "x"]);
    assert_eq!(code, 1);
    assert_eq!(
        err.trim(),
        "nothing to commit; stage changes with `pyn add`, or use `pyn commit -a`"
    );
}

#[test]
fn commit_of_an_unlocked_exclusive_path_names_the_lock_requirement() {
    let (env, ws) = edited_unlocked();
    let (code, err) = refused(&env, &ws, "alice", &["commit", MAP, "-m", "x"]);
    assert_eq!(code, 128);
    assert_eq!(
        err.trim(),
        "fatal: lock_required (409): Content/m.umap is exclusive: lock it before checking in"
    );
    assert_eq!(env.ok(&ws, "alice", &["get", MAP]), "map two");
}

#[test]
fn commit_dash_a_refuses_an_unlocked_exclusive_file_and_commits_nothing() {
    let (env, ws) = edited_unlocked();
    write(&ws, "Source/a.cpp", "two");
    let (code, err) = refused(&env, &ws, "alice", &["commit", "-a", "-m", "x"]);
    assert_eq!(code, 128);
    assert_eq!(
        err.trim(),
        "fatal: Content/m.umap is exclusive and you do not hold its lock; run `pyn lock Content/m.umap` first"
    );
    assert_eq!(env.ok(&ws, "alice", &["get", "Source/a.cpp"]), "one");
}

#[test]
fn commit_while_another_user_holds_the_lock_names_the_holder() {
    let (env, ws) = edited_unlocked();
    env.ok(&ws, "bob", &["lock", MAP]);
    let (code, err) = refused(&env, &ws, "alice", &["commit", MAP, "-m", "x"]);
    assert_eq!(code, 128);
    assert!(
        err.contains("lock_held (409)") && err.contains("Content/m.umap is locked by bob until"),
        "{err}"
    );
    let out = env.run(&ws, "alice", &["add", MAP]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("locked by bob"));
    env.ok(&ws, "alice", &["restore", "--staged", MAP]);
    let (code, err) = refused(&env, &ws, "alice", &["commit", "-a", "-m", "x"]);
    assert_eq!(code, 128);
    assert!(err.contains("locked by bob"), "{err}");
    assert_eq!(env.ok(&ws, "alice", &["get", MAP]), "map two");
}

#[test]
fn a_lease_that_lapses_between_add_and_commit_is_refused_at_commit() {
    let clock = Arc::new(ManualClock::new(Utc::now()));
    let env = start_with_clock(clock.clone());
    env.seed("alice", MAP, "map one", None);
    let ws = clone_with(&env, "ws", &["--no-local-store"]);
    env.ok(&ws, "alice", &["lock", MAP]);
    write(&ws, MAP, "map two");
    env.ok(&ws, "alice", &["add", MAP]);

    clock.advance(Duration::hours(9));
    let (code, err) = refused(&env, &ws, "alice", &["commit", "-m", "x"]);
    assert_eq!(code, 128);
    assert!(
        err.contains("lock_required (409)") && err.contains("lock it before checking in"),
        "{err}"
    );
    assert_eq!(env.ok(&ws, "alice", &["get", MAP]), "map one");

    env.ok(&ws, "alice", &["lock", MAP]);
    env.ok(&ws, "alice", &["commit", "-m", "x"]);
    assert_eq!(env.ok(&ws, "alice", &["get", MAP]), "map two");
}

#[test]
fn an_expired_lease_taken_by_another_user_refuses_the_commit_with_lock_held() {
    let clock = Arc::new(ManualClock::new(Utc::now()));
    let env = start_with_clock(clock.clone());
    env.seed("alice", MAP, "map one", None);
    let ws = clone_with(&env, "ws", &["--no-local-store"]);
    env.ok(&ws, "alice", &["lock", MAP]);
    write(&ws, MAP, "map two");
    env.ok(&ws, "alice", &["add", MAP]);

    clock.advance(Duration::hours(9));
    env.ok(&ws, "bob", &["lock", MAP]);
    let (code, err) = refused(&env, &ws, "alice", &["commit", "-m", "x"]);
    assert_eq!(code, 128);
    assert!(err.contains("locked by bob"), "{err}");
}

#[test]
fn push_after_the_lease_lapses_is_rejected_with_lock_required_and_sends_nothing() {
    let clock = Arc::new(ManualClock::new(Utc::now()));
    let env = start_with_clock(clock.clone());
    env.seed("alice", MAP, "map one", None);
    let ws = clone_with(&env, "ws", &["--local-store"]);
    env.ok(&ws, "alice", &["lock", MAP]);
    write(&ws, MAP, "map two");
    env.ok(&ws, "alice", &["add", MAP]);
    env.ok(&ws, "alice", &["commit", "-m", "map"]);

    clock.advance(Duration::hours(9));
    let (code, err) = refused(&env, &ws, "alice", &["push"]);
    assert_eq!(code, 128);
    assert!(err.contains("(lock required)"), "{err}");
    assert!(err.contains("Content/m.umap"), "{err}");
    assert!(err.contains("hint: Run `pyn lock <path>`"), "{err}");
    assert!(err.contains("nothing was pushed"), "{err}");
    assert_eq!(env.ok(&env.dir("home"), "alice", &["get", MAP]), "map one");

    env.ok(&ws, "alice", &["lock", MAP]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(env.ok(&ws, "alice", &["get", MAP]), "map two");
}

#[test]
fn push_while_another_user_holds_the_lock_is_rejected_with_lock_held() {
    let clock = Arc::new(ManualClock::new(Utc::now()));
    let env = start_with_clock(clock.clone());
    env.seed("alice", MAP, "map one", None);
    let ws = clone_with(&env, "ws", &["--local-store"]);
    env.ok(&ws, "alice", &["lock", MAP]);
    write(&ws, MAP, "map two");
    env.ok(&ws, "alice", &["add", MAP]);
    env.ok(&ws, "alice", &["commit", "-m", "map"]);

    clock.advance(Duration::hours(9));
    env.ok(&ws, "bob", &["lock", MAP]);
    let (code, err) = refused(&env, &ws, "alice", &["push"]);
    assert_eq!(code, 128);
    assert!(err.contains("(locked by someone else)"), "{err}");
    assert!(err.contains("Content/m.umap is locked by bob"), "{err}");
    assert!(err.contains("nothing was pushed"), "{err}");
    assert_eq!(env.ok(&ws, "bob", &["get", MAP]), "map one");
}

#[test]
fn push_rejected_as_non_fast_forward_still_exits_1() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one", None);
    let ws = clone_with(&env, "ws", &["--local-store"]);
    let other = clone_with(&env, "other", &["--local-store"]);
    for (dir, text) in [(&other, "theirs"), (&ws, "mine")] {
        write(dir, "Source/b.cpp", text);
        env.ok(dir, "alice", &["add", "Source/b.cpp"]);
        env.ok(dir, "alice", &["commit", "-m", text]);
    }
    env.ok(&other, "alice", &["push"]);
    let (code, err) = refused(&env, &ws, "alice", &["push"]);
    assert_eq!(code, 1);
    assert!(err.contains("(non-fast-forward)"), "{err}");
}

#[test]
fn restore_of_an_exclusive_path_needs_the_lock() {
    let (env, ws) = edited_unlocked();
    let (code, err) = refused(&env, &ws, "alice", &["restore", MAP, "1", "--yes"]);
    assert_eq!(code, 128);
    assert!(
        err.contains("lock_required (409)") && err.contains("lock it before checking in"),
        "{err}"
    );

    env.ok(&ws, "alice", &["lock", MAP]);
    env.ok(&ws, "alice", &["restore", MAP, "1", "--yes"]);
    assert_eq!(env.ok(&ws, "alice", &["get", MAP]), "map one");
}

#[test]
fn restore_takes_revisions_as_listings_print_them_and_updates_the_workspace() {
    let env = start();
    env.seed("alice", MAP, "map one", None);
    env.seed("alice", MAP, "map two", Some(1));
    let workspaces: [(&str, &[&str]); 2] = [("store", &[]), ("plain", &["--no-local-store"])];
    for (head, (name, extra)) in (2u64..).zip(workspaces) {
        let ws = clone_with(&env, name, extra);
        assert_eq!(
            env.ok(&ws, "alice", &["get", MAP, "--rev", "r1"]),
            "map one"
        );
        env.ok(&ws, "alice", &["lock", MAP, "--base", &format!("r{head}")]);
        let (code, _) = refused(&env, &ws, "alice", &["restore", MAP, "rx", "--yes"]);
        assert_eq!(code, 129);

        env.ok(&ws, "alice", &["restore", MAP, "--source", "r1", "--yes"]);
        assert_eq!(read(&ws, MAP), "map one", "{name}");
        // With local commits the restore is the working copy's change, to be committed and pushed.
        if extra.is_empty() {
            env.ok(&ws, "alice", &["add", MAP]);
            env.ok(&ws, "alice", &["commit", "-m", "back to the first map"]);
            env.ok(&ws, "alice", &["push"]);
        }
        let status: serde_json::Value =
            serde_json::from_str(&env.ok(&ws, "alice", &["--json", "status", MAP])).unwrap();
        assert_eq!(status["counts"]["behind"], 0, "{name}: {status}");
        assert_eq!(status["counts"]["modified"], 0, "{name}: {status}");
        let row = &status["files"][0];
        assert!(
            row.is_null() || row["revision"] == head + 1,
            "{name}: {status}"
        );
    }
}

#[test]
fn restore_of_paths_alone_puts_them_back_to_the_last_commit() {
    const A: &str = "Source/a.cpp";
    const B: &str = "Source/b.cpp";
    let env = start();
    env.seed("alice", MAP, "map one", None);
    env.seed("alice", A, "one", None);
    env.seed("alice", B, "one", None);
    let workspaces: [(&str, &[&str]); 2] = [("store", &[]), ("plain", &["--no-local-store"])];
    for (name, extra) in workspaces {
        let ws = clone_with(&env, name, extra);
        for paths in [
            &[A][..],
            &["--worktree", A],
            &[A, B],
            &["Source"],
            &["."],
            &[A, "."],
            &[".", "Source"],
            &[".", "."],
            &["Source", "Source/"],
        ] {
            write(&ws, A, "two");
            std::fs::remove_file(ws.join(B)).unwrap();
            env.ok(&ws, "alice", &[&["restore"][..], paths].concat());
            assert_eq!(read(&ws, A), "one", "{name}: {paths:?}");
            env.ok(&ws, "alice", &["restore", B]);
            assert_eq!(read(&ws, B), "one", "{name}: {paths:?}");
        }

        write(&ws, A, "two");
        env.ok(&ws, "alice", &["checkout", "--", ".", "Source"]);
        assert_eq!(read(&ws, A), "one", "{name}");

        write(&ws, A, "two");
        env.ok(&ws.join("Source"), "alice", &["restore", "b.cpp", ".."]);
        assert_eq!(read(&ws, A), "one", "{name}");

        write(&ws, A, "staged");
        env.ok(&ws, "alice", &["add", A]);
        write(&ws, A, "later");
        env.ok(&ws, "alice", &["restore", A]);
        assert_eq!(read(&ws, A), "staged", "{name}");

        write(&ws, MAP, "map edited");
        refused(&env, &ws, "alice", &["restore", MAP]);
        assert_eq!(read(&ws, MAP), "map edited", "{name}");
        env.ok(&ws, "alice", &["restore", "--yes", MAP]);
        assert_eq!(read(&ws, MAP), "map one", "{name}");
        assert!(read_only(&ws, MAP), "{name}");

        let (code, err) = refused(&env, &ws, "alice", &["restore", "nofile"]);
        assert!(code == 1 && err.contains("nofile"), "{name}: {code} {err}");
    }
    assert_eq!(env.ok(&env.dir("home"), "alice", &["get", MAP]), "map one");
}

#[test]
fn putting_back_a_new_exclusive_file_asks_before_it_discards_a_later_edit() {
    const POLICY: &str = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"**/*.umap\"]\n";
    // Without a policy file the server's own rules decide, which make `Content/` exclusive.
    for (policy, new) in [(None, "Content/new.umap"), (Some(POLICY), "Art/new.umap")] {
        let env = start();
        env.seed("alice", "Source/a.cpp", "one", None);
        if let Some(text) = policy {
            env.seed("alice", ".pyn/pyn.toml", text, None);
        }
        for (name, extra) in [("store", &[][..]), ("plain", &["--no-local-store"])] {
            let ws = clone_with(&env, name, extra);
            let shared = "Source/new.cpp";
            for path in [new, shared] {
                std::fs::create_dir_all(ws.join(path).parent().unwrap()).unwrap();
                write(&ws, path, "added");
                env.ok(&ws, "alice", &["add", path]);
                write(&ws, path, "later");
            }
            for command in [
                &["restore", new][..],
                &["checkout", "--", new],
                &["restore", "."],
            ] {
                let (code, err) = refused(&env, &ws, "alice", command);
                assert!(code == 128 && err.contains(new), "{name}: {code} {err}");
                assert_eq!(read(&ws, new), "later", "{name}: {command:?}");
                assert_eq!(read(&ws, shared), "later", "{name}: {command:?}");
            }
            env.ok(&ws, "alice", &["restore", shared]);
            assert_eq!(read(&ws, shared), "added", "{name}");
            env.ok(&ws, "alice", &["restore", "--yes", new]);
            assert_eq!(read(&ws, new), "added", "{name}");
            assert!(!read_only(&ws, new), "{name}: a new file needs no lock");

            std::fs::remove_file(ws.join(new)).unwrap();
            env.ok(&ws, "alice", &["restore", new]);
            assert_eq!(read(&ws, new), "added", "{name}");
        }

        // A local commit records the files, of which the server still has no version.
        let ws = env.dir("store");
        let shared = "Source/new.cpp";
        env.ok(&ws, "alice", &["commit", "-m", "new files"]);
        for staged in ["added", "second"] {
            for path in [new, shared] {
                if staged == "second" {
                    write(&ws, path, staged);
                    env.ok(&ws, "alice", &["add", path]);
                }
                write(&ws, path, "later");
            }
            for command in [
                &["restore", new][..],
                &["checkout", "--", new],
                &["restore", "."],
            ] {
                let (code, err) = refused(&env, &ws, "alice", command);
                assert!(code == 128 && err.contains(new), "{staged}: {code} {err}");
                assert_eq!(read(&ws, new), "later", "{staged}: {command:?}");
                assert_eq!(read(&ws, shared), "later", "{staged}: {command:?}");
            }
            env.ok(&ws, "alice", &["restore", shared]);
            assert_eq!(read(&ws, shared), staged);
            env.ok(&ws, "alice", &["checkout", "--yes", "--", new]);
            assert_eq!(read(&ws, new), staged);
            assert!(!read_only(&ws, new), "{staged}: a new file needs no lock");
        }
    }
}

#[test]
fn restore_of_a_path_alone_needs_no_server() {
    let env = start();
    env.seed("alice", MAP, "map one", None);
    env.seed("alice", "Source/a.cpp", "one", None);
    let ws = clone_with(&env, "ws", &[]);
    for path in ["Source/a.cpp", MAP] {
        let before = read(&ws, path);
        write(&ws, path, "edited");
        let out = env.run_with_vars(
            &ws,
            "alice",
            &["restore", "--yes", path],
            "UTC",
            &[("PYN_SERVER", "http://127.0.0.1:1")],
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{path}: {err}");
        assert_eq!(read(&ws, path), before);
    }
}

#[test]
fn restore_of_a_path_locked_by_another_user_names_the_holder() {
    let (env, ws) = edited_unlocked();
    env.ok(&ws, "bob", &["lock", MAP]);
    let (code, err) = refused(&env, &ws, "alice", &["restore", MAP, "1", "--yes"]);
    assert_eq!(code, 128);
    assert!(
        err.contains("lock_held (409)")
            && err.contains("Content/m.umap is locked by bob until")
            && err.contains("Ask bob to unlock it"),
        "{err}"
    );
    assert_eq!(env.ok(&ws, "alice", &["get", MAP]), "map two");
}

#[test]
fn restore_staged_needs_no_lock_and_keeps_the_file() {
    let env = start();
    env.seed("alice", MAP, "map one", None);
    let ws = clone_with(&env, "ws", &["--no-local-store"]);
    env.ok(&ws, "alice", &["lock", MAP]);
    write(&ws, MAP, "map two");
    env.ok(&ws, "alice", &["add", MAP]);
    env.ok(&ws, "alice", &["unlock", MAP]);

    env.ok(&ws, "alice", &["restore", "--staged", MAP]);
    let status = env.ok(&ws, "alice", &["status"]);
    assert!(status.contains("0 staged, 1 modified"), "{status}");
    assert_eq!(read(&ws, MAP), "map two");

    env.ok(&ws, "bob", &["lock", MAP]);
    env.ok(&ws, "alice", &["restore", "--staged", MAP]);
    assert_eq!(read(&ws, MAP), "map two");
}

/// Branch `topic` carries a different version of the map; the workspace is back on `main` with the map edited.
fn topic_with_a_different_map() -> (Env, PathBuf) {
    let env = start();
    env.seed("alice", MAP, "map one", None);
    let ws = clone_with(&env, "ws", &["--no-local-store"]);
    env.ok(&ws, "alice", &["branch", "topic"]);
    env.ok(&ws, "alice", &["switch", "topic"]);
    env.ok(&ws, "alice", &["lock", MAP]);
    write(&ws, MAP, "topic map");
    env.ok(&ws, "alice", &["add", MAP]);
    env.ok(&ws, "alice", &["commit", "-m", "topic map"]);
    env.ok(&ws, "alice", &["switch", "main"]);
    (env, ws)
}

#[test]
fn switch_over_an_edited_unlocked_exclusive_file_is_refused_until_it_is_put_back() {
    let (env, ws) = topic_with_a_different_map();
    write(&ws, MAP, "map edited");
    let (code, err) = refused(&env, &ws, "alice", &["switch", "topic"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("local changes would be overwritten by the switch")
            && err.contains("Content/m.umap")
            && err.contains("nothing was changed"),
        "{err}"
    );
    assert_eq!(read(&ws, MAP), "map edited");

    env.ok(&ws, "alice", &["checkout", "--yes", "--", MAP]);
    assert_eq!(read(&ws, MAP), "map one");
    assert!(read_only(&ws, MAP));
    env.ok(&ws, "alice", &["switch", "topic"]);
    assert_eq!(read(&ws, MAP), "topic map");
}

#[test]
fn switch_over_an_edit_made_under_the_lock_is_refused_and_keeps_the_lock() {
    let (env, ws) = topic_with_a_different_map();
    env.ok(&ws, "alice", &["lock", "--base", "1", MAP]);
    write(&ws, MAP, "map edited");
    let (code, err) = refused(&env, &ws, "alice", &["switch", "topic"]);
    assert_eq!(code, 1);
    assert!(err.contains("Content/m.umap"), "{err}");
    assert_eq!(read(&ws, MAP), "map edited");
    let locks = env.ok(&ws, "alice", &["locks", "--mine"]);
    assert!(locks.contains(MAP), "{locks}");
}

#[test]
fn switch_over_a_file_locked_by_another_user_still_writes_it_read_only() {
    let (env, ws) = topic_with_a_different_map();
    env.ok(&ws, "bob", &["lock", MAP]);
    env.ok(&ws, "alice", &["switch", "topic"]);
    assert_eq!(read(&ws, MAP), "topic map");
    assert!(read_only(&ws, MAP));
}

#[test]
fn checkout_dash_dash_of_an_edited_unlocked_exclusive_file_is_refused_without_confirmation() {
    let (env, ws) = edited_unlocked();
    let (code, err) = refused(&env, &ws, "alice", &["checkout", "--", MAP]);
    assert_eq!(code, 128);
    assert!(
        err.contains("Content/m.umap") && err.contains("not confirmed"),
        "{err}"
    );
    assert_eq!(read(&ws, MAP), "map edited");
}

#[test]
fn checkout_dash_dash_of_an_edited_unlocked_exclusive_file_succeeds_with_yes() {
    let (env, ws) = edited_unlocked();
    env.ok(&ws, "alice", &["checkout", "--yes", "--", MAP]);
    assert_eq!(read(&ws, MAP), "map two");
    assert!(read_only(&ws, MAP));
    let status = env.ok(&ws, "alice", &["status"]);
    assert!(status.contains("everything is up to date"), "{status}");
}

#[test]
fn checkout_dash_dash_of_an_edited_exclusive_file_succeeds_with_the_path_typed() {
    let (env, ws) = edited_unlocked();
    let out = env.run_stdin(&ws, "alice", &["checkout", "--", MAP], "Content/m.umap\n");
    assert!(out.status.success());
    assert_eq!(read(&ws, MAP), "map two");
}

#[test]
fn checkout_dash_dash_of_an_edit_made_under_the_lock_asks_too_and_keeps_the_lock() {
    let (env, ws) = edited_unlocked();
    env.ok(&ws, "alice", &["lock", "--base", "2", MAP]);
    write(&ws, MAP, "map edited");
    let (_, err) = refused(&env, &ws, "alice", &["checkout", "--", MAP]);
    assert!(err.contains("Content/m.umap"), "{err}");
    assert_eq!(read(&ws, MAP), "map edited");
    env.ok(&ws, "alice", &["checkout", "--yes", "--", MAP]);
    assert_eq!(read(&ws, MAP), "map two");
}

#[test]
fn checkout_dash_dash_of_an_edited_path_locked_by_another_user_needs_confirmation_then_restores_it_read_only()
 {
    let (env, ws) = edited_unlocked();
    env.ok(&ws, "bob", &["lock", MAP]);
    refused(&env, &ws, "alice", &["checkout", "--", MAP]);
    assert_eq!(read(&ws, MAP), "map edited");
    env.ok(&ws, "alice", &["checkout", "--yes", "--", MAP]);
    assert_eq!(read(&ws, MAP), "map two");
    assert!(read_only(&ws, MAP));
}

#[test]
fn checkout_dash_dash_of_an_unchanged_exclusive_file_needs_no_confirmation() {
    let (env, ws) = edited_unlocked();
    env.ok(&ws, "alice", &["checkout", "--yes", "--", MAP]);
    env.ok(&ws, "alice", &["checkout", "--", MAP]);
    assert_eq!(read(&ws, MAP), "map two");
}

#[test]
fn checkout_dash_dash_of_an_edited_shared_file_still_discards_silently() {
    let (env, ws) = edited_unlocked();
    write(&ws, "Source/a.cpp", "two");
    env.ok(&ws, "alice", &["checkout", "--", "Source/a.cpp"]);
    assert_eq!(read(&ws, "Source/a.cpp"), "one");
}

#[test]
fn checkout_branch_dash_dash_of_an_edited_exclusive_file_is_refused_without_confirmation() {
    let (env, ws) = edited_unlocked();
    let (_, err) = refused(&env, &ws, "alice", &["checkout", "main", "--", MAP]);
    assert!(err.contains("Content/m.umap"), "{err}");
    assert_eq!(read(&ws, MAP), "map edited");
    env.ok(&ws, "alice", &["checkout", "--yes", "main", "--", MAP]);
    assert_eq!(read(&ws, MAP), "map two");
}

#[test]
fn checkout_source_dash_dash_of_an_untracked_file_asks_before_overwriting_it() {
    let (env, ws) = edited_unlocked();
    env.seed("alice", "Source/new.cpp", "from the server", None);
    write(&ws, "Source/new.cpp", "my own work");
    refused(
        &env,
        &ws,
        "alice",
        &["checkout", "main", "--", "Source/new.cpp"],
    );
    assert_eq!(read(&ws, "Source/new.cpp"), "my own work");
    env.ok(
        &ws,
        "alice",
        &["checkout", "--yes", "main", "--", "Source/new.cpp"],
    );
    assert_eq!(read(&ws, "Source/new.cpp"), "from the server");
}

#[test]
fn checkout_source_dash_dash_of_an_edited_shared_file_asks_before_overwriting_it() {
    let (env, ws) = edited_unlocked();
    write(&ws, "Source/a.cpp", "two");
    refused(
        &env,
        &ws,
        "alice",
        &["checkout", "main", "--", "Source/a.cpp"],
    );
    assert_eq!(read(&ws, "Source/a.cpp"), "two");
    env.ok(
        &ws,
        "alice",
        &["checkout", "--yes", "main", "--", "Source/a.cpp"],
    );
    assert_eq!(read(&ws, "Source/a.cpp"), "one");
}

#[test]
fn checkout_source_dash_dash_over_content_equal_to_the_source_asks_nothing() {
    let (env, ws) = edited_unlocked();
    env.seed("alice", "Source/new.cpp", "from the server", None);
    write(&ws, "Source/new.cpp", "from the server");
    write(&ws, MAP, "map two");
    env.ok(
        &ws,
        "alice",
        &["checkout", "main", "--", "Source/new.cpp", MAP],
    );
    assert_eq!(read(&ws, "Source/new.cpp"), "from the server");
}

fn make_executable(ws: &Path, path: &str) {
    std::fs::set_permissions(ws.join(path), std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn checkout_source_dash_dash_of_a_file_only_its_mode_changed_asks_first() {
    let (env, ws) = edited_unlocked();
    for path in [MAP, "Source/a.cpp"] {
        let text = if path == MAP { "map two" } else { "one" };
        write(&ws, path, text);
        make_executable(&ws, path);
        refused(&env, &ws, "alice", &["checkout", "main", "--", path]);
        assert!(!read_only(&ws, path));
        env.ok(&ws, "alice", &["checkout", "--yes", "main", "--", path]);
        let mode = std::fs::metadata(ws.join(path))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0, "{path}");
    }
}

#[test]
fn checkout_source_dash_dash_of_an_untracked_link_asks_first() {
    let (env, ws) = edited_unlocked();
    env.seed("alice", "Source/new.cpp", "from the server", None);
    let at = ws.join("Source/new.cpp");
    for target in ["nowhere", "from the server"] {
        std::os::unix::fs::symlink(target, &at).unwrap();
        refused(
            &env,
            &ws,
            "alice",
            &["checkout", "main", "--", "Source/new.cpp"],
        );
        assert!(at.is_symlink());
        std::fs::remove_file(&at).unwrap();
    }
}

#[test]
fn checkout_source_dash_dash_stops_before_writing_when_a_folder_is_in_the_way() {
    let (env, ws) = edited_unlocked();
    env.seed("alice", "Source/new.cpp", "from the server", None);
    let at = ws.join("Source/new.cpp");
    std::fs::create_dir_all(at.join("sub")).unwrap();
    std::fs::write(at.join("sub/mine.txt"), "mine").unwrap();
    write(&ws, "Source/a.cpp", "edited");
    refused(
        &env,
        &ws,
        "alice",
        &["checkout", "--yes", "main", "--", "Source"],
    );
    assert_eq!(read(&ws, "Source/a.cpp"), "edited");
    assert!(at.join("sub/mine.txt").exists());
}

#[test]
fn checkout_source_dash_dash_of_several_paths_asks_once_and_changes_nothing_when_refused() {
    let (env, ws) = edited_unlocked();
    env.seed("alice", "Source/new.cpp", "from the server", None);
    env.seed("alice", "Source/same.cpp", "same", None);
    write(&ws, "Source/new.cpp", "mine");
    write(&ws, "Source/same.cpp", "same");
    write(&ws, "Source/a.cpp", "edited");
    refused(&env, &ws, "alice", &["checkout", "main", "--", "."]);
    assert_eq!(read(&ws, "Source/new.cpp"), "mine");
    assert_eq!(read(&ws, "Source/a.cpp"), "edited");
    assert_eq!(read(&ws, MAP), "map edited");
}

#[test]
fn merge_over_an_edited_unlocked_exclusive_file_is_refused_until_it_is_put_back() {
    let (env, ws) = topic_with_a_different_map();
    write(&ws, MAP, "map edited");
    let (code, err) = refused(&env, &ws, "alice", &["merge", "topic"]);
    assert_eq!(code, 128);
    assert!(
        err.contains("your local changes to the following files would be overwritten by merge")
            && err.contains("Content/m.umap")
            && err.contains("nothing was changed"),
        "{err}"
    );
    assert_eq!(read(&ws, MAP), "map edited");

    env.ok(&ws, "alice", &["checkout", "--yes", "--", MAP]);
    env.ok(&ws, "alice", &["merge", "topic"]);
    assert_eq!(read(&ws, MAP), "topic map");
}

#[test]
fn a_merge_waits_for_another_users_lock_then_brings_the_later_revision_in_read_only() {
    let (env, ws) = topic_with_a_different_map();
    env.ok(&ws, "bob", &["lock", MAP]);
    let err = env.fails(&ws, "alice", &["merge", "topic"]);
    assert!(err.contains("lock_held") && err.contains("bob"), "{err}");
    env.ok(&ws, "bob", &["unlock", MAP]);
    env.ok(&ws, "alice", &["merge", "topic"]);
    assert_eq!(read(&ws, MAP), "topic map");
    assert!(read_only(&ws, MAP));
}

#[test]
fn lock_and_unlock_take_several_paths_and_report_each_refusal() {
    const OTHER: &str = "Content/n.umap";
    const THIRD: &str = "Content/o.umap";
    let env = start();
    for path in [MAP, OTHER, THIRD] {
        env.seed("alice", path, "map", None);
    }
    let ws = clone_with(&env, "ws", &[]);
    let theirs = clone_with(&env, "theirs", &[]);
    env.ok(&theirs, "bob", &["lock", OTHER]);

    let out = env.run(&ws, "alice", &["lock", MAP, OTHER, THIRD]);
    assert_eq!(out.status.code(), Some(128));
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(
        stdout.contains(&format!("locked {MAP}")) && stdout.contains(&format!("locked {THIRD}")),
        "{stdout}"
    );
    assert!(
        stderr.contains(OTHER) && stderr.contains("lock_held"),
        "{stderr}"
    );
    assert!(stderr.contains("1 of 3 paths not locked"), "{stderr}");
    assert!(!read_only(&ws, MAP) && !read_only(&ws, THIRD));

    let out = env.ok(&ws, "alice", &["unlock", MAP, THIRD]);
    assert!(
        out.contains(&format!("unlocked {MAP}")) && out.contains(&format!("unlocked {THIRD}")),
        "{out}"
    );
    assert!(read_only(&ws, MAP) && read_only(&ws, THIRD));
    let locks = env.ok(&ws, "alice", &["locks"]);
    assert!(
        !locks.contains(MAP) && !locks.contains(THIRD) && locks.contains(OTHER),
        "{locks}"
    );

    let (code, _) = refused(&env, &ws, "alice", &["lock", "--base", "1", MAP, THIRD]);
    assert_eq!(code, 129);
    let (code, _) = refused(&env, &ws, "alice", &["--json", "lock", MAP, THIRD]);
    assert_eq!(code, 129);
    let (code, _) = refused(&env, &ws, "alice", &["lock"]);
    assert_eq!(code, 129);
}

#[test]
fn new_files_push_without_locks_and_changing_more_than_the_limit_says_so() {
    let env = start_empty();
    let home = env.dir("home");
    env.ok(
        &home,
        "alice",
        &["repo", "create", "art", "--max-locks", "1"],
    );
    let ws = env.dir("art");
    let source = env.source("alice/art");
    env.ok(
        &home,
        "alice",
        &["clone", source.as_str(), ws.to_str().unwrap()],
    );
    let ws = pyn_git::canonicalize(&ws).unwrap();
    let files = ["a.png", "b.png"];
    for file in files {
        write(&ws, file, "one");
    }
    env.ok(&ws, "alice", &["add", "."]);
    env.ok(&ws, "alice", &["commit", "-m", "two new images"]);
    let status = env.ok(&ws, "alice", &["status"]);
    assert!(!status.contains("needs lock"), "{status}");
    env.ok(&ws, "alice", &["push"]);
    assert!(files.iter().all(|f| read_only(&ws, f)));

    for file in files {
        write(&ws, file, "two");
    }
    env.ok(&ws, "alice", &["commit", "-a", "-m", "change both"]);
    let status = env.ok(&ws, "alice", &["status"]);
    assert!(status.contains("needs lock"), "{status}");
    let (code, err) = refused(&env, &ws, "alice", &["push"]);
    assert_eq!(code, 128, "{err}");
    assert!(
        err.contains("change 2 existing exclusive files")
            && err.contains("lock limit here is 1")
            && err.contains("pyn reset HEAD~1"),
        "{err}"
    );

    env.ok(&ws, "alice", &["reset", "HEAD~1"]);
    for file in files {
        env.ok(&ws, "alice", &["lock", file]);
        env.ok(&ws, "alice", &["commit", file, "-m", "change one"]);
        env.ok(&ws, "alice", &["push"]);
    }
}

/// The push to `side` carries main's commit adding the map, then an edit of it: the map is not new to the edit.
#[test]
fn a_file_an_outgoing_server_commit_brings_in_is_not_new_after_it() {
    let env = start();
    let rules = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\"]\n";
    env.seed("alice", ".pyn/pyn.toml", rules, None);
    let ws = clone_with(&env, "ws", &[]);
    std::fs::write(ws.join("shared.txt"), "one").unwrap();
    env.ok(&ws, "alice", &["add", "shared.txt"]);
    env.ok(&ws, "alice", &["commit", "-m", "shared"]);
    env.ok(&ws, "alice", &["push", "origin", "main:side"]);
    env.ok(&ws, "alice", &["push"]);
    env.seed("alice", MAP, "theirs", None);
    env.ok(&ws, "alice", &["pull"]);
    write(&ws, MAP, "mine");
    env.ok(&ws, "alice", &["commit", "-a", "-m", "edit"]);

    let (code, err) = refused(&env, &ws, "alice", &["push", "origin", "main:side"]);
    assert_eq!(code, 128, "{err}");
    assert!(
        err.contains("lock required") && err.contains("never taken"),
        "{err}"
    );
    env.ok(&ws, "alice", &["lock", MAP]);
    env.ok(&ws, "alice", &["push", "origin", "main:side"]);
}

#[test]
fn locking_a_folder_is_refused_with_path_is_folder_and_a_trailing_slash_does_not_get_round_it() {
    let (env, ws) = edited_unlocked();
    env.seed("alice", "Content/pack.umap/part.bin", "part", None);
    for folder in ["Content/pack.umap", "Content/pack.umap/"] {
        let (code, err) = refused(&env, &ws, "alice", &["lock", folder]);
        assert_ne!(code, 0, "{folder}");
        assert!(err.contains("per file"), "{folder}: {err}");
    }
    env.ok(&ws, "alice", &["lock", MAP]);
}

/// Decision #2666: a deleted exclusive path takes content again only under the lock, which a stale copy cannot get.
#[test]
fn a_deleted_path_needs_pyn_lock_before_a_file_is_added_there_again() {
    let env = start();
    env.seed("alice", MAP, "map one", None);
    let ws = clone_with(&env, "ws", &["--local-store"]);
    env.ok(&ws, "alice", &["lock", MAP]);
    env.ok(&ws, "alice", &["rm", MAP]);
    env.ok(&ws, "alice", &["commit", "-m", "remove"]);
    env.ok(&ws, "alice", &["push"]);

    env.ok(&ws, "alice", &["update", "--revision", "HEAD~1", MAP]);
    let (_, err) = refused(&env, &ws, "alice", &["lock", MAP]);
    assert!(err.contains("stale_base"), "{err}");
    write(&ws, MAP, "old map, edited");
    env.ok(&ws, "alice", &["add", MAP]);
    env.ok(&ws, "alice", &["commit", "-m", "bring it back"]);
    let (_, err) = refused(&env, &ws, "alice", &["push"]);
    assert!(err.contains("pyn lock"), "{err}");

    let other = clone_with(&env, "other", &["--local-store"]);
    std::fs::create_dir_all(other.join("Content")).unwrap();
    write(&other, MAP, "unrelated");
    env.ok(&other, "bob", &["add", MAP]);
    env.ok(&other, "bob", &["commit", "-m", "new map"]);
    let (code, err) = refused(&env, &other, "bob", &["push"]);
    assert_eq!(code, 128);
    assert!(err.contains("pyn lock"), "{err}");
    env.ok(&other, "bob", &["lock", MAP]);
    env.ok(&other, "bob", &["push"]);
    assert_eq!(env.ok(&other, "bob", &["get", MAP]), "unrelated");
}

#[test]
fn a_server_commit_at_a_deleted_path_names_pyn_lock() {
    let env = start();
    env.seed("alice", MAP, "map one", None);
    let ws = clone_with(&env, "ws", &["--no-local-store"]);
    env.ok(&ws, "alice", &["lock", MAP]);
    env.ok(&ws, "alice", &["rm", MAP]);
    env.ok(&ws, "alice", &["commit", "-m", "remove"]);

    std::fs::create_dir_all(ws.join("Content")).unwrap();
    write(&ws, MAP, "unrelated");
    env.ok(&ws, "alice", &["add", MAP]);
    let (_, err) = refused(&env, &ws, "alice", &["commit", "-m", "x"]);
    assert!(err.contains("pyn lock"), "{err}");
    env.ok(&ws, "alice", &["lock", MAP]);
    env.ok(&ws, "alice", &["commit", "-m", "x"]);
    assert_eq!(env.ok(&ws, "alice", &["get", MAP]), "unrelated");
}

const POLICY: &str = ".pyn/pyn.toml";
const SHARED: &str = "[meta]\ndefault = \"shared\"\n";

/// A server whose policy makes `exclusive` so, with the map at r1, and a workspace of it.
fn with_policy(exclusive: Option<&str>) -> (Env, PathBuf) {
    let env = start();
    let rules = match exclusive {
        Some(folder) => format!("{SHARED}[exclusive]\npaths = [\"{folder}\"]\n"),
        None => SHARED.to_string(),
    };
    env.seed("alice", POLICY, &rules, None);
    env.seed("alice", "Source/a.cpp", "one", None);
    let ws = clone_with(&env, "ws", &[]);
    (env, ws)
}

fn change_policy(env: &Env, rules: &str) {
    env.ok(&env.dir("seed"), "alice", &["lock", POLICY]);
    env.seed("alice", POLICY, rules, Some(1));
}

/// Why the server lacks the branch `work` that the workspace is on.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Lacks {
    NeverPushed,
    DeletedHere,
    DeletedElsewhere,
}

const LACKS: [Lacks; 3] = [
    Lacks::NeverPushed,
    Lacks::DeletedHere,
    Lacks::DeletedElsewhere,
];

impl Lacks {
    /// Puts `ws` on `work`; `change` is what it does before the server loses the branch.
    fn begin(self, env: &Env, ws: &Path, change: impl FnOnce()) {
        match self {
            Lacks::NeverPushed => drop(env.ok(ws, "alice", &["switch", "-c", "work"])),
            _ => env.server_branch(ws, "alice", "work"),
        }
        change();
        match self {
            Lacks::NeverPushed => {}
            Lacks::DeletedHere => {
                env.ok(ws, "alice", &["push", "origin", "--delete", "work"]);
            }
            Lacks::DeletedElsewhere => {
                env.ok(&env.dir("seed"), "alice", &["branch", "-D", "work"]);
            }
        }
    }

    fn push(self) -> &'static [&'static str] {
        match self {
            Lacks::NeverPushed => &["push", "--set-upstream", "origin", "work"],
            _ => &["push"],
        }
    }
}

/// Runs every command that a refusal names, in order; each has to work.
fn follow(env: &Env, ws: &Path, refused: &str) {
    let named: Vec<&str> = (refused.split('`').skip(1).step_by(2))
        .filter(|s| s.starts_with("pyn "))
        .collect();
    assert!(!named.is_empty(), "{refused}");
    for command in named {
        let words = command.split(' ').skip(1);
        let args: Vec<&str> = words.map(|w| if w == "<path>" { MAP } else { w }).collect();
        let out = env.run(ws, "alice", &args);
        let why = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{refused}\n`{command}`: {why}");
    }
}

fn commit_map(env: &Env, ws: &Path, text: &str) {
    write(ws, MAP, text);
    env.ok(ws, "alice", &["add", MAP]);
    env.ok(ws, "alice", &["commit", "-m", text]);
}

fn map_on_work(env: &Env) -> String {
    let fresh = clone_with(env, "fresh", &[]);
    env.ok(&fresh, "alice", &["switch", "work"]);
    read(&fresh, MAP)
}

/// The server judges the push of a branch it lacks by the policy at the commit it starts from, and grants locks by the
/// default branch's.
#[test]
fn a_branch_from_before_its_file_was_shared_is_pushed_by_the_commands_the_refusal_names() {
    for lacks in LACKS {
        let (env, ws) = with_policy(Some("Content/"));
        env.seed("alice", MAP, "map one", None);
        env.ok(&ws, "alice", &["pull"]);
        lacks.begin(&env, &ws, || {});
        change_policy(&env, SHARED);
        env.ok(&ws, "alice", &["fetch"]);
        commit_map(&env, &ws, "map edited");

        let refused = env.fails(&ws, "alice", lacks.push());
        assert!(refused.contains("lock required"), "{lacks:?}: {refused}");
        follow(&env, &ws, &refused);
        env.ok(&ws, "alice", lacks.push());
        assert_eq!(map_on_work(&env), "map edited", "{lacks:?}");
    }
}

#[test]
fn a_branch_pushed_from_another_one_is_published_by_the_commands_the_refusal_names() {
    let (env, ws) = with_policy(Some("Content/"));
    env.seed("alice", MAP, "map one", None);
    env.ok(&ws, "alice", &["pull"]);
    env.ok(&ws, "alice", &["switch", "-c", "work"]);
    commit_map(&env, &ws, "map edited");
    env.ok(&ws, "alice", &["switch", "main"]);
    change_policy(&env, SHARED);

    let push = ["push", "origin", "work"];
    let refused = env.fails(&ws, "alice", &push);
    follow(&env, &ws, &refused);
    env.ok(&ws, "alice", &push);
    assert_eq!(map_on_work(&env), "map edited");
}

/// The server grants the lock only for the default branch's version until it has the branch.
#[test]
fn a_branch_with_another_version_than_the_default_one_is_pushed_by_the_commands_the_refusal_names()
{
    for lacks in LACKS {
        let (env, ws) = with_policy(Some("Content/"));
        env.seed("alice", MAP, "map one", None);
        env.ok(&ws, "alice", &["pull"]);
        lacks.begin(&env, &ws, || {
            if lacks != Lacks::NeverPushed {
                env.ok(&ws, "alice", &["lock", MAP]);
                commit_map(&env, &ws, "map pushed");
                env.ok(&ws, "alice", &["push"]);
            }
        });
        if lacks == Lacks::NeverPushed {
            env.seed("alice", MAP, "map two", Some(1));
            env.ok(&ws, "alice", &["fetch"]);
        }
        commit_map(&env, &ws, "map edited");

        let refused = env.fails(&ws, "alice", lacks.push());
        follow(&env, &ws, &refused);
        env.ok(&ws, "alice", lacks.push());
        assert_eq!(map_on_work(&env), "map edited", "{lacks:?}");
    }
}

#[test]
fn the_commands_that_publish_a_branch_leave_one_with_the_name_of_their_helper_alone() {
    let (env, ws) = with_policy(Some("Content/"));
    env.seed("alice", MAP, "map one", None);
    env.ok(&ws, "alice", &["pull"]);
    env.ok(&ws, "alice", &["switch", "-c", "work-start"]);
    write(&ws, "Source/a.cpp", "other work");
    env.ok(&ws, "alice", &["commit", "-a", "-m", "other work"]);
    env.ok(&ws, "alice", &["switch", "main"]);
    env.ok(&ws, "alice", &["branch", "work-start-2/more"]);
    Lacks::NeverPushed.begin(&env, &ws, || {});
    change_policy(&env, SHARED);
    env.ok(&ws, "alice", &["fetch"]);
    commit_map(&env, &ws, "map edited");

    let push = Lacks::NeverPushed.push();
    let refused = env.fails(&ws, "alice", push);
    assert!(refused.contains("`pyn branch work-start-3 "), "{refused}");
    follow(&env, &ws, &refused);
    env.ok(&ws, "alice", push);
    assert_eq!(map_on_work(&env), "map edited");
    env.ok(&ws, "alice", &["switch", "work-start"]);
    assert_eq!(read(&ws, "Source/a.cpp"), "other work");
}

/// No helper name can be inside the local branch `work`, so one is made beside it.
#[test]
fn the_helper_of_a_branch_named_inside_a_local_one_is_not_put_inside_it() {
    let (env, ws) = with_policy(Some("Content/"));
    env.seed("alice", MAP, "map one", None);
    env.ok(&ws, "alice", &["pull"]);
    env.ok(&ws, "alice", &["switch", "-c", "work"]);
    commit_map(&env, &ws, "map edited");
    change_policy(&env, SHARED);
    env.ok(&ws, "alice", &["fetch"]);

    let push = ["push", "origin", "work:work/alice"];
    let limit = std::time::Duration::from_secs(60);
    let out = env.run_open_stdin(&ws, "alice", &push, &[], limit);
    let out = out.expect("the push never ended");
    let refused = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{refused}");
    follow(&env, &ws, &refused);
    env.ok(&ws, "alice", &push);
}

#[test]
fn a_lock_held_by_someone_else_is_waited_for_after_the_branch_is_published() {
    let (env, ws) = with_policy(Some("Content/"));
    env.seed("alice", MAP, "map one", None);
    env.ok(&ws, "alice", &["pull"]);
    Lacks::NeverPushed.begin(&env, &ws, || {});
    env.seed("alice", MAP, "map two", Some(1));
    env.ok(&ws, "alice", &["fetch"]);
    commit_map(&env, &ws, "map edited");
    let seed = env.dir("seed");
    env.ok(&seed, "bob", &["lock", MAP]);

    let push = Lacks::NeverPushed.push();
    let refused = env.fails(&ws, "alice", push);
    let publish = refused.find("`pyn push origin work-start:work`");
    let wait = refused.find("Wait for the holder");
    assert!(publish.is_some() && publish < wait, "{refused}");
    env.ok(&seed, "bob", &["unlock", MAP]);
    let (waited, _way_out) = refused.split_once("To push your other work").unwrap();
    follow(&env, &ws, waited);
    env.ok(&ws, "alice", push);
    assert_eq!(map_on_work(&env), "map edited");
}

#[test]
fn a_deleted_branch_needs_no_lock_for_what_was_pushed_under_one() {
    for lacks in [Lacks::DeletedHere, Lacks::DeletedElsewhere] {
        for more in [false, true] {
            let (env, ws) = with_policy(Some("Content/"));
            env.seed("alice", MAP, "map one", None);
            env.ok(&ws, "alice", &["pull"]);
            lacks.begin(&env, &ws, || {
                env.ok(&ws, "alice", &["lock", MAP]);
                commit_map(&env, &ws, "map edited");
                env.ok(&ws, "alice", &["push"]);
            });
            if more {
                write(&ws, "Source/a.cpp", "two");
                env.ok(&ws, "alice", &["commit", "-a", "-m", "two"]);
            }
            let held = env.ok(&ws, "alice", &["locks"]);
            assert!(!held.contains(MAP), "{held}");

            env.ok(&ws, "alice", &["push"]);
            assert_eq!(map_on_work(&env), "map edited", "{lacks:?}, {more}");
        }
    }
}

#[test]
fn a_pushed_commit_is_replayed_and_pushed_again_once_its_branch_is_deleted_from_here() {
    let (env, ws) = with_policy(Some("Content/"));
    env.seed("alice", MAP, "map one", None);
    env.ok(&ws, "alice", &["pull"]);
    Lacks::DeletedHere.begin(&env, &ws, || {
        env.ok(&ws, "alice", &["lock", MAP]);
        commit_map(&env, &ws, "map edited");
        env.ok(&ws, "alice", &["push"]);
    });
    env.seed("alice", "Source/b.cpp", "newer", None);
    env.ok(&ws, "alice", &["fetch"]);
    env.ok(&ws, "alice", &["rebase", "origin/main"]);

    let refused = env.fails(&ws, "alice", &["push"]);
    follow(&env, &ws, &refused);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(map_on_work(&env), "map edited");
}

#[test]
fn a_deleted_branch_moved_to_the_default_one_locks_its_version() {
    let (env, ws) = with_policy(Some("Content/"));
    env.seed("alice", MAP, "map one", None);
    env.ok(&ws, "alice", &["pull"]);
    Lacks::DeletedElsewhere.begin(&env, &ws, || {});
    env.seed("alice", MAP, "map two", Some(1));
    env.ok(&ws, "alice", &["fetch"]);
    env.ok(&ws, "alice", &["merge", "origin/main"]);
    commit_map(&env, &ws, "map three");

    let refused = env.fails(&ws, "alice", &["push"]);
    follow(&env, &ws, &refused);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(map_on_work(&env), "map three");
}

#[test]
fn a_new_branch_from_before_its_file_was_exclusive_is_pushed_without_the_lock() {
    let (env, ws) = with_policy(None);
    env.ok(&ws, "alice", &["switch", "-c", "work"]);
    change_policy(
        &env,
        &format!("{SHARED}[exclusive]\npaths = [\"Source/\"]\n"),
    );
    write(&ws, "Source/a.cpp", "two");
    env.ok(&ws, "alice", &["add", "Source/a.cpp"]);
    env.ok(&ws, "alice", &["commit", "-m", "two"]);
    env.ok(&ws, "alice", Lacks::NeverPushed.push());
}

/// The lock brings in the default branch's version of a map that is not edited here.
#[test]
fn a_lock_on_a_deleted_branch_leaves_it_to_be_pushed() {
    for lacks in [Lacks::DeletedHere, Lacks::DeletedElsewhere] {
        let (env, ws) = with_policy(Some("Content/"));
        env.seed("alice", MAP, "map one", None);
        env.ok(&ws, "alice", &["pull"]);
        lacks.begin(&env, &ws, || {});
        write(&ws, "Source/a.cpp", "two");
        env.ok(&ws, "alice", &["commit", "-a", "-m", "two"]);
        env.seed("alice", MAP, "map two", Some(1));

        env.ok(&ws, "alice", &["lock", MAP]);
        env.ok(&ws, "alice", &["push"]);
    }
}

/// Before the server has the branch it knows only the default branch's map, which is another version, is shared or is
/// not there.
#[test]
fn a_lock_that_only_the_branch_gives_names_the_commands_that_publish_it() {
    for lacks in LACKS {
        for default in ["newer", "shared", "missing"] {
            if (lacks, default) == (Lacks::NeverPushed, "missing") {
                continue;
            }
            let state = format!("{lacks:?}, {default}");
            let (env, ws) = with_policy(Some("Content/"));
            if default != "missing" {
                env.seed("alice", MAP, "map one", None);
                env.ok(&ws, "alice", &["pull"]);
            }
            lacks.begin(&env, &ws, || {
                if default == "missing" {
                    std::fs::create_dir_all(ws.join("Content")).unwrap();
                    commit_map(&env, &ws, "map one");
                    env.ok(&ws, "alice", &["push"]);
                }
            });
            match default {
                "newer" => env.seed("alice", MAP, "map two", Some(1)),
                "shared" => change_policy(&env, SHARED),
                _ => {}
            }
            env.ok(&ws, "alice", &["fetch"]);
            commit_map(&env, &ws, "map edited");

            let refused = env.fails(&ws, "alice", &["lock", MAP]);
            assert!(!refused.contains("pyn pull"), "{state}: {refused}");
            follow(&env, &ws, &refused);
            env.ok(&ws, "alice", &["lock", MAP]);
            env.ok(&ws, "alice", &["push"]);
            assert_eq!(map_on_work(&env), "map edited", "{state}");
        }
    }
}

/// The branch has the version where it starts, and none of its commits changes the map.
#[test]
fn a_replay_that_leaves_the_file_as_the_branch_starts_with_it_needs_no_lock() {
    for lacks in LACKS {
        let (env, ws) = with_policy(Some("Content/"));
        env.seed("alice", MAP, "map one", None);
        env.ok(&ws, "alice", &["pull"]);
        env.ok(&ws, "alice", &["switch", "-c", "topic"]);
        commit_map(&env, &ws, "map of topic");
        commit_map(&env, &ws, "map of topic again");
        env.ok(&ws, "alice", &["switch", "main"]);
        lacks.begin(&env, &ws, || {});
        change_policy(&env, SHARED);
        env.ok(&ws, "alice", &["fetch"]);

        let out = env.run(&ws, "alice", &["cherry-pick", "topic"]);
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(said.contains("CONFLICT (exclusive)"), "{lacks:?}: {said}");
        env.ok(&ws, "alice", &["checkout", "--ours", "--", MAP]);
        env.ok(&ws, "alice", &["add", MAP]);
        env.ok(&ws, "alice", &["cherry-pick", "--continue"]);
        assert_eq!(read(&ws, MAP), "map one", "{lacks:?}");
    }
}

/// The map is exclusive where `work` starts and shared on the default branch, so its lock can be had only on `work`.
#[test]
fn a_replay_on_a_branch_the_server_lacks_is_not_concluded_without_the_lock_its_push_needs() {
    for lacks in LACKS {
        for (replay, of) in [
            ("cherry-pick", "topic"),
            ("revert", "HEAD~1"),
            ("rebase", "topic"),
        ] {
            let state = format!("{lacks:?}, {replay}");
            let (env, ws) = with_policy(Some("Content/"));
            env.seed("alice", MAP, "map one", None);
            env.ok(&ws, "alice", &["pull"]);
            env.ok(&ws, "alice", &["switch", "-c", "topic"]);
            commit_map(&env, &ws, "map of topic");
            env.ok(&ws, "alice", &["switch", "main"]);
            lacks.begin(&env, &ws, || {});
            commit_map(&env, &ws, "map mine");
            if replay == "revert" {
                commit_map(&env, &ws, "map mine again");
            }
            change_policy(&env, SHARED);
            env.ok(&ws, "alice", &["fetch"]);

            let stop_and_choose = || {
                let out = env.run(&ws, "alice", &[replay, of]);
                let said = String::from_utf8_lossy(&out.stderr);
                assert_eq!(out.status.code(), Some(1), "{state}: {said}");
                assert!(said.contains("CONFLICT (exclusive)"), "{state}: {said}");
                env.ok(&ws, "alice", &["checkout", "--theirs", "--", MAP]);
                env.ok(&ws, "alice", &["add", MAP]);
            };
            stop_and_choose();
            let refused = env.fails(&ws, "alice", &[replay, "--continue"]);
            follow(&env, &ws, &refused);
            stop_and_choose();
            // The revert has the version of the server's tip, which is concluded without the lock once there is one.
            if replay != "revert" {
                let refused = env.fails(&ws, "alice", &[replay, "--continue"]);
                assert!(
                    refused.contains(&format!("`pyn lock {MAP}`")),
                    "{state}: {refused}"
                );
            }
            env.ok(&ws, "alice", &["lock", MAP]);
            env.ok(&ws, "alice", &[replay, "--continue"]);
            env.ok(&ws, "alice", &["push"]);
            let chosen = match replay {
                "cherry-pick" => "map of topic",
                "revert" => "map one",
                _ => "map mine",
            };
            assert_eq!(map_on_work(&env), chosen, "{state}");
        }
    }
}
