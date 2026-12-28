//! `pull`, `merge`, `switch`, `commit`, `commit --amend` and `push` killed before each of their writes in turn, with and without the
//! local store: nothing is lost, the next command works and clears up what was left (#2571).

use std::collections::BTreeMap;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::common::{self, Env, REPO, start};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Killed {
    Pull,
    Merge,
    Switch,
    Commit,
    Amend,
    Push,
}

/// The shim that kills, built once per run.
pub(crate) fn shim() -> &'static Path {
    static SHIM: OnceLock<PathBuf> = OnceLock::new();
    SHIM.get_or_init(|| {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"));
        let made = dir.join(format!("stop-{}.so", std::process::id()));
        let source = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/stop_at_write.c"
        );
        let status = Command::new("cc")
            .args(["-shared", "-fPIC", "-o"])
            .arg(&made)
            .args([source, "-ldl"])
            .status()
            .expect("a C compiler");
        assert!(status.success());
        // Renamed over the last run's, which a run beside this one may have loaded.
        let out = dir.join("stop_at_write.so");
        std::fs::rename(made, &out).unwrap();
        out
    })
}

fn write(ws: &Path, path: &str, text: &str) {
    let file = ws.join(path);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    if file.exists() {
        common::make_writable(&file);
    }
    std::fs::write(file, text).unwrap();
}

fn clone(env: &Env, name: &str, store: bool) -> PathBuf {
    let ws = env.dir(name);
    let flag = if store {
        "--local-store"
    } else {
        "--no-local-store"
    };
    let source = env.source(REPO);
    env.ok(
        &env.dir("home"),
        "alice",
        &["clone", flag, &source, ws.to_str().unwrap()],
    );
    ws.canonicalize().unwrap()
}

fn commit(env: &Env, ws: &Path, path: &str, text: &str) {
    write(ws, path, text);
    env.ok(ws, "alice", &["add", path]);
    env.ok(ws, "alice", &["commit", "-m", path]);
}

const LINES: &str = "1\n2\n3\n4\n5\n6\n7\n8\n9\n";

/// A workspace with work of its own, and what a teammate has published since.
fn prepare(killed: Killed, store: bool) -> (Env, PathBuf) {
    let env = start();
    for (path, text) in [
        ("Source/a.txt", "a\n"),
        ("Source/b.txt", "b\n"),
        ("Source/both.txt", LINES),
        ("Source/t.txt", "t\n"),
        ("Source/gone.txt", "gone\n"),
        ("Source/old/deep.txt", "deep\n"),
        ("Content/m.umap", "map\n"),
    ] {
        env.seed("alice", path, text, None);
    }
    let ws = clone(&env, "ws", store);
    let mate = clone(&env, "mate", true);
    let theirs = matches!(killed, Killed::Pull | Killed::Merge | Killed::Switch);
    if theirs {
        if killed != Killed::Pull {
            env.ok(&mate, "alice", &["switch", "-c", "side"]);
        }
        write(&mate, "Source/t.txt", "theirs\n");
        write(&mate, "Source/both.txt", &LINES.replace("1\n", "theirs\n"));
        write(&mate, "Source/new/n.txt", "n\n");
        write(&mate, "Content/m.umap", "their map\n");
        env.ok(&mate, "alice", &["lock", "Content/m.umap"]);
        env.ok(&mate, "alice", &["add", "."]);
        env.ok(
            &mate,
            "alice",
            &["rm", "Source/gone.txt", "Source/old/deep.txt"],
        );
        env.ok(&mate, "alice", &["commit", "-m", "theirs"]);
        match killed {
            Killed::Pull => env.ok(&mate, "alice", &["push"]),
            _ => env.ok(&mate, "alice", &["push", "-u", "origin", "side"]),
        };
    }
    if killed == Killed::Merge && store {
        env.ok(&ws, "alice", &["fetch"]);
        env.ok(&ws, "alice", &["branch", "side", "origin/side"]);
    }
    if store && killed != Killed::Switch {
        commit(&env, &ws, "Source/mine.txt", "committed\n");
        if killed == Killed::Push {
            commit(
                &env,
                &ws,
                "Source/both.txt",
                &LINES.replace("9\n", "committed\n"),
            );
            // The push releases this lock, which the rerun must not ask for again.
            env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
            commit(&env, &ws, "Content/m.umap", "committed map\n");
        }
    }
    write(&ws, "Source/a.txt", "edited\n");
    write(&ws, "Source/b.txt", "staged\n");
    write(&ws, "Source/added.txt", "added\n");
    // As git, a merge that is not a fast-forward refuses staged changes.
    if !(killed == Killed::Merge || store && killed == Killed::Pull) {
        env.ok(&ws, "alice", &["add", "Source/b.txt", "Source/added.txt"]);
    }
    if killed == Killed::Amend {
        env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
        commit(&env, &ws, "Content/m.umap", "committed map\n");
    }
    if matches!(killed, Killed::Commit | Killed::Amend) {
        env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
        write(&ws, "Content/m.umap", "edited map\n");
        env.ok(&ws, "alice", &["add", "Content/m.umap"]);
    }
    write(&ws, "Source/untracked.txt", "untracked\n");
    (env, ws)
}

fn command(killed: Killed) -> &'static [&'static str] {
    match killed {
        Killed::Pull => &["pull"],
        Killed::Merge => &["merge", "side"],
        Killed::Switch => &["switch", "side"],
        Killed::Commit => &["commit", "-m", "mine"],
        Killed::Amend => &["commit", "--amend", "-m", "mine"],
        Killed::Push => &["push"],
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn files(dir: &Path, at: &Path, into: &mut BTreeMap<String, String>) {
    for entry in std::fs::read_dir(at).unwrap() {
        let path = entry.unwrap().path();
        let name = path.strip_prefix(dir).unwrap().to_str().unwrap().to_owned();
        // Objects, logs and caches may differ, and a push killed after the server took it leaves its edit bases.
        if [
            "store/objects",
            "store/logs",
            "local_only/cache",
            "state/refs.lock",
            "state/lines.json",
            "state/edit_bases.toml",
        ]
        .iter()
        .any(|skip| name.ends_with(skip))
        {
            continue;
        }
        if path.is_dir() {
            // Empty folders are not compared: git does not track them either.
            files(dir, &path, into);
        } else {
            let content = if name.starts_with(".pyn") {
                String::new()
            } else {
                text(&std::fs::read(&path).unwrap())
            };
            into.insert(name, content);
        }
    }
}

/// Publishes what is left to publish and reports what the person and a teammate then see.
fn outcome(env: &Env, ws: &Path, store: bool) -> Result<String, String> {
    let run = |args: &[&str]| {
        let out = env.run(ws, "alice", args);
        if out.status.success() {
            Ok(text(&out.stdout))
        } else {
            Err(format!(
                "`pyn {}` failed: {}",
                args.join(" "),
                text(&out.stderr)
            ))
        }
    };
    // A command that changes the workspace, which clears what a killed one left.
    run(&["add", "Source/untracked.txt"])?;
    let status = run(&["status", "--short"])?;
    let mut mine = BTreeMap::new();
    files(ws, ws, &mut mine);
    let subjects = run(&["log", "--format=%s"])?;
    if store && let Err(why) = run(&["push"]) {
        let upstream = why.split("pyn push --set-upstream origin ").nth(1);
        let Some(branch) = upstream.and_then(|b| b.split_whitespace().next()) else {
            return Err(why);
        };
        run(&["push", "--set-upstream", "origin", branch])?;
    }
    let other = clone(env, "seen", true);
    let branches = run(&["branch", "--show-current"])?;
    if branches.trim() != "main" {
        env.ok(&other, "alice", &["switch", branches.trim()]);
    }
    let mut server = BTreeMap::new();
    files(&other, &other, &mut server);
    server.retain(|name, _| !name.starts_with(".pyn"));
    let published = env.ok(&other, "alice", &["log", "--format=%s"]);
    let seen = format!(
        "branch {branches}status\n{status}log\n{subjects}files {mine:#?}\nserver log\n{published}server {server:#?}"
    );
    // Merge messages name the server, whose port differs between runs.
    Ok(seen.replace(&env.url, "URL"))
}

/// Runs the command again after it was killed, doing what a refusal or `status` says, as a person would.
fn recover(env: &Env, ws: &Path, killed: Killed) -> Result<(), String> {
    let status = || {
        let out = env.run(ws, "alice", &["status"]);
        match out.status.success() {
            true => Ok(text(&out.stdout)),
            false => Err(format!("status failed: {}", text(&out.stderr))),
        }
    };
    let advice = |args: &[&str]| {
        let out = env.run(ws, "alice", args);
        match out.status.success() {
            true => Ok(()),
            false => Err(format!(
                "`pyn {}` failed: {}",
                args.join(" "),
                text(&out.stderr)
            )),
        }
    };
    status()?;
    let mut said = String::new();
    for _ in 0..3 {
        let out = env.run(ws, "alice", command(killed));
        said = format!("{}{}", text(&out.stdout), text(&out.stderr));
        if out.status.success() || (killed == Killed::Commit && said.contains("nothing")) {
            if status()?.contains("behind (head")
                && killed != Killed::Commit
                && killed != Killed::Push
            {
                advice(&["update"])?;
            }
            return Ok(());
        }
        if said.contains("put them back with `pyn checkout -- <path>`") {
            for line in said.lines().filter_map(|l| l.strip_prefix('\t')) {
                let path = line.split(" (").next().unwrap_or(line);
                advice(&["checkout", "--yes", "--", path])?;
            }
        } else if said.contains("`pyn update`") {
            advice(&["update"])?;
        } else if let Some(lock) = said
            .split("fatal: ")
            .find_map(|l| l.split_once(": another command holds this lock"))
        {
            // As git says of a ref lock that a killed command left.
            std::fs::remove_file(lock.0).map_err(|e| e.to_string())?;
        } else {
            break;
        }
    }
    Err(format!(
        "`pyn {}` again failed: {said}",
        command(killed).join(" ")
    ))
}

fn kill_at(env: &Env, ws: &Path, killed: Killed, at: usize, log: &Path) -> Output {
    let (at, log) = (at.to_string(), log.to_str().unwrap());
    let vars = [
        ("LD_PRELOAD", shim().to_str().unwrap()),
        ("PYN_STOP_AT", &at),
        ("PYN_STOP_ROOT", ws.to_str().unwrap()),
        ("PYN_STOP_LOG", log),
    ];
    env.run_with_vars(ws, "alice", command(killed), "UTC", &vars)
}

/// Pushes a killed commit as it is, without running the commit again; compared only where the commit was made.
fn push_first(env: &Env, ws: &Path, expected: &str) -> Result<(), String> {
    let run = |args: &[&str]| {
        let out = env.run(ws, "alice", args);
        match out.status.success() {
            true => Ok(text(&out.stdout)),
            false => Err(format!(
                "`pyn {}` failed: {}",
                args.join(" "),
                text(&out.stderr)
            )),
        }
    };
    run(&["push"])?;
    if run(&["log", "--format=%s"])?.lines().next() != Some("mine") {
        return Ok(());
    }
    compare(&outcome(env, ws, true)?, expected)
}

fn compare(seen: &str, expected: &str) -> Result<(), String> {
    if seen == expected {
        return Ok(());
    }
    let other: Vec<_> = (seen.lines().filter(|l| !expected.lines().any(|e| e == *l)))
        .chain(std::iter::once("-- missing --"))
        .chain(expected.lines().filter(|l| !seen.lines().any(|s| s == *l)))
        .collect();
    Err(format!("ends differently:\n{}", other.join("\n")))
}

/// What goes wrong after a kill before change `at`; `None` once the command ends before reaching it.
fn point(
    (killed, store, push): (Killed, bool, bool),
    at: usize,
    expected: &str,
) -> Option<Result<(), String>> {
    let (env, ws) = prepare(killed, store);
    let log = env.dir("stop").join("log");
    let out = kill_at(&env, &ws, killed, at, &log);
    if out.status.signal() != Some(9) {
        assert!(
            out.status.success(),
            "{killed:?} {store}: {}",
            text(&out.stderr)
        );
        return None;
    }
    let steps = std::fs::read_to_string(&log).unwrap_or_default();
    let last = steps.lines().last().unwrap_or_default().to_owned();
    let found = if push {
        push_first(&env, &ws, expected)
    } else {
        recover(&env, &ws, killed)
            .and_then(|()| outcome(&env, &ws, store))
            .and_then(|seen| compare(&seen, expected))
    };
    Some(found.map_err(|why| format!("killed before {last}: {why}")))
}

/// Runs the command to its end with the shim only logging, and returns each change it makes, one per line.
fn steps_of(env: &Env, ws: &Path, killed: Killed) -> (Output, String) {
    let log = env.dir("stop").join("steps");
    let out = kill_at(env, ws, killed, 1_000_000_000, &log);
    (out, std::fs::read_to_string(&log).unwrap_or_default())
}

/// The first and last change of each kind (the same operation on the same kind of path), as the numbers to kill before.
/// A step repeated for each file, object or write of one protocol is then not rerun for every copy.
fn chosen(steps: &str) -> Vec<usize> {
    let mut kinds: Vec<(String, usize, usize)> = Vec::new();
    for line in steps.lines() {
        let mut parts = line.splitn(3, ' ');
        let (Some(n), Some(what), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let n: usize = n.parse().unwrap();
        let mut kind = format!("{what} ");
        let (mut word, mut run) = (String::new(), 0);
        for c in path.chars().chain(['/']) {
            if c.is_ascii_hexdigit() {
                run += 1;
                word.push(c);
            } else {
                if run >= 12 || word.chars().all(|d| d.is_ascii_digit()) && !word.is_empty() {
                    kind.push('#');
                } else {
                    kind.push_str(&word);
                }
                (word, run) = (String::new(), 0);
                kind.push(c);
            }
        }
        kind.pop();
        // Files of the workspace share a kind; folders and the state kept in `.pyn` stay apart.
        if !path.starts_with(".pyn") && !matches!(what, "mkdir" | "rmdir" | "send") {
            kind = format!("{what} {}", path.rsplit_once('/').map_or("", |(d, _)| d));
        }
        match kinds.iter_mut().find(|k| k.0 == kind) {
            Some(k) => k.2 = n,
            None => kinds.push((kind, n, n)),
        }
    }
    let mut at: Vec<usize> = kinds.iter().flat_map(|k| [k.1, k.2]).collect();
    at.sort_unstable();
    at.dedup();
    at
}

/// Calls `work` for each of `points` on as many threads as the machine has cores, with spare ones for the waiting.
fn spread<T: Send>(points: &[usize], work: impl Fn(usize) -> T + Sync) -> Vec<(usize, T)> {
    let next = AtomicUsize::new(0);
    let done = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        for _ in 0..cores * 3 {
            scope.spawn(|| {
                while let Some(&at) = points.get(next.fetch_add(1, Ordering::SeqCst)) {
                    let result = work(at);
                    done.lock().unwrap().push((at, result));
                }
            });
        }
    });
    let mut done = done.into_inner().unwrap();
    done.sort_by_key(|d| d.0);
    done
}

fn every_point(killed: Killed, store: bool, push: bool) -> Vec<String> {
    let (env, ws) = prepare(killed, store);
    let (out, steps) = steps_of(&env, &ws, killed);
    assert!(
        out.status.success(),
        "{killed:?} {store}: {}",
        text(&out.stderr)
    );
    let expected = outcome(&env, &ws, store).unwrap();
    let points = chosen(&steps);
    eprintln!(
        "{killed:?} store={store} push={push}: {} of {} points",
        points.len(),
        steps.lines().count()
    );
    spread(&points, |at| point((killed, store, push), at, &expected))
        .into_iter()
        .filter_map(|(at, found)| Some((at, found?.err()?)))
        .map(|(at, why)| format!("{killed:?} store={store} push={push} #{at} {why}"))
        .collect()
}

#[test]
fn a_command_killed_before_any_of_its_writes_loses_nothing() {
    let mut found = Vec::new();
    for killed in [
        Killed::Pull,
        Killed::Merge,
        Killed::Switch,
        Killed::Commit,
        Killed::Amend,
        Killed::Push,
    ] {
        for store in [true, false] {
            if matches!(killed, Killed::Amend | Killed::Push) && !store {
                continue;
            }
            found.extend(every_point(killed, store, false));
            if store && matches!(killed, Killed::Commit | Killed::Amend) {
                found.extend(every_point(killed, store, true));
            }
        }
    }
    assert!(
        found.is_empty(),
        "{} points fail\n{}",
        found.len(),
        found.join("\n\n")
    );
}

/// The amended commit holds content no record covers, so no kill may make it pass for an edit of the current revision.
#[test]
fn a_killed_amend_of_an_unrecorded_commit_is_not_published() {
    let unrecorded = || {
        let (env, ws) = prepare(Killed::Amend, true);
        std::fs::remove_file(ws.join(".pyn/local_only/state/edit_bases.toml")).unwrap();
        (env, ws)
    };
    let (env, ws) = unrecorded();
    let (out, steps) = steps_of(&env, &ws, Killed::Amend);
    assert!(out.status.success());
    let points = chosen(&steps);
    spread(&points, |at| {
        let (env, ws) = unrecorded();
        let log = env.dir("stop").join("log");
        let out = kill_at(&env, &ws, Killed::Amend, at, &log);
        assert_eq!(out.status.signal(), Some(9), "killed before change {at}");
        let out = env.run(&ws, "alice", &["push"]);
        // A kill before the branch moved leaves the unrecorded commit, which is refused all the same.
        assert!(
            !out.status.success(),
            "killed before change {at}: {}",
            text(&out.stdout)
        );
        if text(&out.stderr).contains("`pyn reset HEAD~1`") {
            env.ok(&ws, "alice", &["reset", "HEAD~1"]);
            env.ok(&ws, "alice", &["add", "Content/m.umap"]);
            env.ok(&ws, "alice", &["commit", "-m", "again"]);
            env.ok(&ws, "alice", &["push"]);
        }
    });
}
