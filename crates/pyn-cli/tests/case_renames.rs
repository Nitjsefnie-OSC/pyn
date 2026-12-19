//! A file or folder that changes only its case arrives like any other change, also where both names are one file, as on
//! Windows and macOS (#2562). The outcome is the same on every disk, so the tests do not ask which one they run on.

use crate::common;

use std::path::{Path, PathBuf};

use common::{Env, REPO, start};

const OLD: &str = "Content/Map.umap";
const NEW: &str = "Content/map.umap";
const STORES: [&[&str]; 2] = [&[], &["--no-local-store"]];
/// Old name, new name and new content of each file renamed on the server; all were "one".
const RENAMES: [[&str; 3]; 5] = [
    ["Arena.txt", "arena.txt", "one"],
    ["Edited.txt", "edited.txt", "two"],
    ["Source/a.txt", "source/a.txt", "one"],
    ["Source/Deep/b.txt", "source/deep/b.txt", "two"],
    [OLD, NEW, "two"],
];

fn clone(env: &Env, name: &str, user: &str, extra: &[&str]) -> PathBuf {
    let ws = env.dir(name);
    let source = env.source(REPO);
    let mut args = vec!["clone"];
    args.extend(extra);
    args.extend([source.as_str(), ws.to_str().unwrap()]);
    env.ok(&env.dir("home"), user, &args);
    ws
}

fn write(ws: &Path, path: &str, text: &str) {
    let target = ws.join(path);
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    if target.exists() {
        common::make_writable(&target);
    }
    std::fs::write(target, text).unwrap();
}

/// The tracked and untracked files as the disk spells them, with their content.
fn files(ws: &Path) -> Vec<(String, String)> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, String)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.strip_prefix(root).unwrap().to_str().unwrap();
            let name = name.replace(std::path::MAIN_SEPARATOR, "/");
            if name == ".pyn" {
                continue;
            }
            match path.is_dir() {
                true => walk(root, &path, out),
                false => out.push((name, std::fs::read_to_string(&path).unwrap())),
            }
        }
    }
    let mut out = Vec::new();
    walk(ws, ws, &mut out);
    out.sort();
    out
}

/// Alice's workspace, and Bob's renames published on `branch`.
fn renamed(store: &[&str], branch: &str, prepare: impl Fn(&Env, &Path)) -> (Env, PathBuf) {
    let env = start();
    for [old, ..] in RENAMES {
        env.seed("alice", old, "one", None);
    }
    env.seed("alice", "other.txt", "other", None);
    let ws = clone(&env, "ws", "alice", store);
    let bob = clone(&env, "bob", "bob", &[]);
    if branch != "main" {
        env.ok(&bob, "bob", &["switch", "-c", branch]);
    }
    // In two steps, as any disk can.
    for [old, ..] in RENAMES {
        if old.ends_with(".umap") {
            env.ok(&bob, "bob", &["lock", old]);
        }
        env.ok(&bob, "bob", &["rm", old]);
    }
    env.ok(&bob, "bob", &["commit", "-m", "remove"]);
    let _ = std::fs::remove_dir_all(bob.join("Source"));
    for [_, new, text] in RENAMES {
        write(&bob, new, text);
        env.ok(&bob, "bob", &["add", new]);
    }
    env.ok(&bob, "bob", &["commit", "-m", "add"]);
    env.ok(&bob, "bob", &["push", "-u", "origin", branch]);
    for lock in [OLD, NEW] {
        env.run(&bob, "bob", &["unlock", lock]);
    }
    prepare(&env, &ws);
    if store.is_empty() {
        env.ok(&ws, "alice", &["fetch"]);
    }
    (env, ws)
}

fn commit_as(env: &Env, ws: &Path, user: &str, path: &str, text: &str) {
    write(ws, path, text);
    env.ok(ws, user, &["add", path]);
    env.ok(ws, user, &["commit", "-m", path]);
}

fn commit(env: &Env, ws: &Path, path: &str, text: &str) {
    commit_as(env, ws, "alice", path, text);
}

/// Fails unless the work tree has exactly the tracked files under their new or old names, and `status` lists none.
fn check(env: &Env, ws: &Path, new: bool, case: &str) {
    let mut found = files(ws);
    found.retain(|(name, _)| name != "other.txt" && !name.ends_with("notes.md"));
    let mut wanted: Vec<_> = RENAMES
        .iter()
        .map(|[old, renamed, text]| match new {
            true => (renamed.to_string(), text.to_string()),
            false => (old.to_string(), "one".to_string()),
        })
        .collect();
    wanted.sort();
    let status = env.ok(ws, "alice", &["status", "--porcelain"]);
    assert_eq!(found, wanted, "{case}\n{status}");
    assert!(
        status.lines().all(|l| l.ends_with("notes.md")),
        "{case}\n{status}"
    );
}

type Way = (&'static str, &'static [&'static str], bool);
/// The branch with the renames, the command that brings them, and whether Alice has a commit of her own.
const WAYS: [Way; 7] = [
    ("main", &["update"], false),
    ("main", &["pull"], false),
    ("main", &["pull", "--no-rebase"], true),
    ("main", &["pull", "--rebase"], true),
    ("work", &["switch", "work"], false),
    ("work", &["merge", "work"], false),
    ("work", &["merge", "--no-ff", "work"], false),
];

/// Runs `test` over every way and store that go together, at once.
fn each(test: impl Fn(Way, &'static [&'static str], &str) + Sync) {
    std::thread::scope(|scope| {
        for way in WAYS {
            for store in STORES {
                if store.is_empty() || !way.2 {
                    let test = &test;
                    scope.spawn(move || test(way, store, &format!("{:?} {store:?}", way.1)));
                }
            }
        }
    });
}

fn bring(env: &Env, ws: &Path, command: &[&str], store: &[&str]) -> std::process::Output {
    let mut command = command.to_vec();
    if store.is_empty() && command[0] == "merge" {
        *command.last_mut().unwrap() = "origin/work";
    }
    env.run(ws, "alice", &command)
}

#[test]
fn a_rename_of_only_the_case_arrives_with_its_content() {
    each(|(branch, command, own), store, case| {
        let (env, ws) = renamed(store, branch, |env, ws| {
            if own {
                commit(env, ws, "other.txt", "changed");
            }
            write(ws, "Source/notes.md", "mine");
            if branch == "work" {
                env.ok(ws, "alice", &["lock", OLD]);
                env.ok(ws, "alice", &["lock", NEW]);
            }
        });
        let out = bring(&env, &ws, command, store);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{case}: {err}");
        check(&env, &ws, true, case);
        assert!(files(&ws).iter().any(|(_, text)| text == "mine"), "{case}");
        if command[0] == "switch" {
            for (to, new) in [("main", false), ("work", true)] {
                env.ok(&ws, "alice", &["switch", to]);
                check(&env, &ws, new, case);
            }
        }
    });
}

#[test]
fn work_on_a_file_under_its_old_case_is_named_and_kept() {
    each(|(branch, command, own), store, case| {
        for names in [&["Arena.txt", "Source/a.txt"][..], &[OLD]] {
            let (env, ws) = renamed(store, branch, |env, ws| {
                if own {
                    commit(env, ws, "other.txt", "changed");
                }
                if branch == "work" {
                    env.ok(ws, "alice", &["lock", OLD]);
                    env.ok(ws, "alice", &["lock", NEW]);
                }
                for name in names {
                    write(ws, name, "mine");
                }
            });
            // An update leaves an exclusive file that was changed here behind and brings the rest.
            let skips = names == [OLD]
                && (command == ["update"] || !store.is_empty() && command == ["pull"]);
            for staged in [false, true] {
                let case = format!("{case}, staged {staged}");
                if staged {
                    for name in names {
                        env.ok(&ws, "alice", &["add", name]);
                    }
                }
                let out = bring(&env, &ws, command, store);
                let text = [out.stdout, out.stderr].concat();
                let text = String::from_utf8_lossy(&text);
                assert_eq!(out.status.success(), skips, "{case}: {text}");
                for name in names {
                    let mine = (name.to_string(), "mine".to_string());
                    assert!(files(&ws).contains(&mine), "{case}: {text}");
                    // Staged changes of any kind stop some commands before they look at the files.
                    assert!(staged || text.contains(name), "{case}: {text}");
                }
            }
            for name in names {
                env.ok(&ws, "alice", &["restore", "--staged", name]);
                env.ok(&ws, "alice", &["checkout", "--yes", "--", name]);
            }
            let out = bring(&env, &ws, command, store);
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{case}: {err}");
            check(&env, &ws, true, case);
        }
    });
}

#[test]
fn an_abort_brings_the_old_case_back_and_a_resolution_keeps_the_new_one() {
    for (store, start, abort) in [
        (
            STORES[0],
            &["pull", "--no-rebase"][..],
            &["pull", "--abort"][..],
        ),
        (STORES[0], &["pull", "--rebase"], &["pull", "--abort"]),
        (STORES[1], &["merge", "work"], &["merge", "--abort"]),
    ] {
        let case = format!("{start:?} {store:?}");
        let branch = if start[0] == "merge" { "work" } else { "main" };
        let (env, ws) = renamed(store, branch, |env, ws| {
            let bob = env.dir("bob");
            commit_as(env, &bob, "bob", "other.txt", "theirs");
            env.ok(&bob, "bob", &["push"]);
            if store.is_empty() {
                return commit(env, ws, "other.txt", "ours");
            }
            write(ws, "other.txt", "ours");
            env.ok(ws, "alice", &["commit", "other.txt", "-m", "ours"]);
            env.ok(ws, "alice", &["lock", NEW]);
        });
        let stop = || {
            let out = env.run(&ws, "alice", start);
            let err = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(1), "{case}: {err}");
        };
        stop();
        env.ok(&ws, "alice", abort);
        check(&env, &ws, false, &case);
        stop();
        write(&ws, "other.txt", "both");
        env.ok(&ws, "alice", &["add", "other.txt"]);
        env.ok(&ws, "alice", &["commit", "-m", "both"]);
        check(&env, &ws, true, &case);
    }
}

#[test]
fn a_reset_brings_back_the_old_case_of_files_and_folders() {
    let (env, ws) = renamed(&[], "work", |_, _| ());
    let shared = || RENAMES.into_iter().filter(|[old, ..]| *old != OLD);
    for [old, ..] in shared() {
        env.ok(&ws, "alice", &["rm", old]);
    }
    env.ok(&ws, "alice", &["commit", "-m", "remove"]);
    let _ = std::fs::remove_dir_all(ws.join("Source"));
    for [_, new, text] in shared() {
        commit(&env, &ws, new, text);
    }
    write(&ws, "source/notes.md", "mine");
    env.ok(&ws, "alice", &["reset", "--hard", "--yes", "HEAD~5"]);
    check(&env, &ws, false, "reset");
    assert!(files(&ws).iter().any(|(_, text)| text == "mine"));
}

#[test]
fn a_map_a_lock_brought_in_gives_way_to_its_rename_only_while_it_is_unedited() {
    for command in [&["pull"][..], &["update"], &["switch", "work"]] {
        for edited in [false, true] {
            let case = format!("{command:?}, edited {edited}");
            let env = start();
            env.seed("alice", "other.txt", "one", None);
            env.seed("bob", OLD, "first", None);
            let ws = clone(&env, "ws", "alice", &[]);
            env.seed("alice", "other.txt", "two", Some(1));
            env.seed("bob", OLD, "second", Some(1));
            env.ok(&ws, "alice", &["lock", OLD]);
            env.ok(&ws, "alice", &["unlock", OLD]);

            let bob = clone(&env, "bob", "bob", &[]);
            let branch = if command[0] == "switch" {
                "work"
            } else {
                "main"
            };
            if branch == "work" {
                env.ok(&bob, "bob", &["switch", "-c", branch]);
            }
            env.ok(&bob, "bob", &["lock", OLD]);
            env.ok(&bob, "bob", &["rm", OLD]);
            env.ok(&bob, "bob", &["commit", "-m", "remove"]);
            commit_as(&env, &bob, "bob", NEW, "third");
            env.ok(&bob, "bob", &["push", "-u", "origin", branch]);
            env.ok(&ws, "alice", &["fetch"]);
            if edited {
                write(&ws, OLD, "mine");
            }
            let out = env.run(&ws, "alice", command);
            let text = [out.stdout, out.stderr].concat();
            let text = String::from_utf8_lossy(&text);
            // An update skips the file and brings the rest.
            let passes = !edited || command == ["update"];
            assert_eq!(out.status.success(), passes, "{case}: {text}");
            let map = match edited {
                true => (OLD.to_string(), "mine".to_string()),
                false => (NEW.to_string(), "third".to_string()),
            };
            let found = files(&ws);
            assert!(
                found.contains(&map) && (edited || found.len() == 2),
                "{case}: {found:?}"
            );
            assert!(!edited || text.contains(OLD), "{case}: {text}");
        }
    }
}

#[test]
fn an_update_leaves_a_committed_edit_under_its_old_case_and_brings_the_rest() {
    let (env, ws) = renamed(&[], "main", |env, ws| commit(env, ws, "Edited.txt", "ours"));
    env.ok(&ws, "alice", &["update"]);
    let found = files(&ws);
    for (name, text) in [("Edited.txt", "ours"), ("arena.txt", "one"), (NEW, "two")] {
        assert!(found.contains(&(name.into(), text.into())), "{found:?}");
    }
}
