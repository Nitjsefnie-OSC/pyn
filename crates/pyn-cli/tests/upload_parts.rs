//! Uploads stay under a proxy's request body limit, a failed part is sent again or resumed, and a refusal says who
//! refused it.

use crate::common;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use common::{Env, REPO, start, start_empty, start_without_packed, start_without_packed_objects};
use pyn_testkit::front::Seen;

pub(crate) const MIB: usize = 1 << 20;

/// Bytes that neither compress nor repeat (splitmix64).
pub(crate) fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed;
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = x;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        out.extend_from_slice(&(z ^ (z >> 31)).to_le_bytes());
    }
    out.truncate(len);
    out
}

fn workspace(env: &Env) -> PathBuf {
    env.seed("alice", "Docs/readme.txt", "hello\n", None);
    let ws = env.dir("ws");
    env.ok(
        &env.dir("home"),
        "alice",
        &["clone", &env.source(REPO), ws.to_str().unwrap()],
    );
    pyn_git::canonicalize(&ws).unwrap()
}

fn commit(env: &Env, ws: &Path, files: &[(String, Vec<u8>)]) {
    for (path, bytes) in files {
        let target = ws.join(path);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, bytes).unwrap();
        env.ok(ws, "alice", &["add", path]);
    }
    env.ok(ws, "alice", &["commit", "-m", "files"]);
}

fn chunk_puts(seen: &[Seen]) -> Vec<&Seen> {
    seen.iter()
        .filter(|s| s.method == "PUT" && s.path.ends_with("/objects/chunk"))
        .collect()
}

pub(crate) fn largest(seen: &[Seen]) -> usize {
    seen.iter().map(|s| s.size).max().unwrap_or(0)
}

#[test]
fn a_push_over_the_part_size_never_sends_a_larger_body() {
    let env = start();
    let ws = workspace(&env);
    env.ok(&ws, "alice", &["config", "set", "upload_part_size", "8MiB"]);
    let mut files: Vec<(String, Vec<u8>)> = (0..12)
        .map(|i| (format!("Source/f{i:02}.bin"), noise(MIB - 1000, i + 1)))
        .collect();
    files.push(("Source/big.bin".into(), noise(12 * MIB, 99)));
    commit(&env, &ws, &files);
    env.front.cap(Some(8 * MIB));

    env.ok(&ws, "alice", &["push"]);
    let seen = env.front.take();
    assert!(
        seen.iter().all(|s| s.status < 400),
        "a request was refused: {seen:?}"
    );
    assert!(largest(&seen) <= 8 * MIB, "{seen:?}");
    assert!(
        seen.iter()
            .any(|s| s.method == "POST" && s.path.ends_with("/objects/packed")),
        "the small files that do not fit the push pack go up in a pack of their own"
    );
    assert!(seen.iter().any(|s| s.path.ends_with("/push/packed")));

    let other = env.dir("other");
    env.ok(
        &env.dir("home"),
        "alice",
        &["clone", &env.source(REPO), other.to_str().unwrap()],
    );
    for (path, bytes) in &files {
        assert!(std::fs::read(other.join(path)).unwrap() == *bytes, "{path}");
    }
}

#[test]
fn a_large_file_pushed_without_packed_transfer_goes_up_in_chunks() {
    let env = start_without_packed();
    let ws = workspace(&env);
    let big = noise(12 * MIB, 7);
    commit(&env, &ws, &[("Source/big.bin".into(), big)]);
    env.front.cap(Some(8 * MIB));

    env.ok(&ws, "alice", &["push"]);
    let seen = env.front.take();
    assert!(seen.iter().all(|s| s.status < 400), "{seen:?}");
    assert!(largest(&seen) <= pyn_chunk::MAX_CHUNK, "{seen:?}");
    assert!(chunk_puts(&seen).len() > 2);
}

#[test]
fn a_failed_part_is_sent_again() {
    let env = start();
    let ws = workspace(&env);
    commit(&env, &ws, &[("Source/big.bin".into(), noise(6 * MIB, 3))]);
    env.front.fail("/objects/chunk", 0, 1);

    env.ok(&ws, "alice", &["push"]);
    let seen = env.front.take();
    let puts = chunk_puts(&seen);
    assert_eq!(puts.iter().filter(|s| s.status == 502).count(), 1);
    let stored: Vec<&str> = puts
        .iter()
        .filter(|s| s.status == 200)
        .map(|s| s.digest.as_str())
        .collect();
    assert_eq!(
        stored.len(),
        stored.iter().collect::<HashSet<_>>().len(),
        "each part is stored once"
    );
}

#[test]
fn a_push_that_stops_part_way_resumes_with_the_missing_parts() {
    let env = start();
    let ws = workspace(&env);
    commit(&env, &ws, &[("Source/big.bin".into(), noise(12 * MIB, 4))]);
    env.front.fail("/objects/chunk", 2, usize::MAX);

    env.fails(&ws, "alice", &["push"]);
    let first: HashSet<String> = chunk_puts(&env.front.take())
        .iter()
        .filter(|s| s.status == 200)
        .map(|s| s.digest.clone())
        .collect();
    assert_eq!(first.len(), 2);

    env.front.stop_failing();
    env.ok(&ws, "alice", &["push"]);
    let seen = env.front.take();
    let second: Vec<&Seen> = chunk_puts(&seen);
    assert!(!second.is_empty());
    assert!(
        second.iter().all(|s| !first.contains(&s.digest)),
        "a stored part was sent again"
    );
}

#[test]
fn a_file_refused_by_a_front_names_the_file_its_size_and_the_front() {
    let env = start();
    let ws = workspace(&env);
    commit(&env, &ws, &[("Source/big.bin".into(), noise(6 * MIB, 5))]);
    env.front.cap(Some(128 << 10));

    let err = env.fails(&ws, "alice", &["push"]);
    assert!(err.contains("Source/big.bin (6.0 MiB)"), "{err}");
    assert!(err.contains("in front of the pyn server"), "{err}");
    assert!(err.contains("docs/deployment/operations.md"), "{err}");
}

#[test]
fn a_push_request_refused_by_a_front_points_at_the_part_size() {
    let env = start();
    let ws = workspace(&env);
    let files: Vec<(String, Vec<u8>)> = (0..8)
        .map(|i| (format!("Source/f{i}.bin"), noise(MIB - 1000, i + 20)))
        .collect();
    commit(&env, &ws, &files);
    env.front.cap(Some(4 * MIB));
    let err = env.fails(&ws, "alice", &["push"]);
    assert!(err.contains("in front of the pyn server"), "{err}");
    assert!(err.contains("upload_part_size"), "{err}");

    env.ok(&ws, "alice", &["config", "set", "upload_part_size", "4MiB"]);
    env.front.take();
    env.ok(&ws, "alice", &["push"]);
    let seen = env.front.take();
    assert!(largest(&seen) <= 4 * MIB, "{seen:?}");
}

/// A git repository made by pyn with one commit of `files`.
fn git_home(env: &Env, name: &str, files: &[(String, Vec<u8>)]) -> PathBuf {
    let dir = env.dir(name);
    env.ok(&dir, "alice", &["init-git", "-b", "main"]);
    for (path, bytes) in files {
        std::fs::write(dir.join(path), bytes).unwrap();
    }
    env.ok(&dir, "alice", &["add", "."]);
    let who = [
        ("GIT_AUTHOR_NAME", "Ann"),
        ("GIT_AUTHOR_EMAIL", "ann@example.com"),
        ("GIT_COMMITTER_NAME", "Cy"),
        ("GIT_COMMITTER_EMAIL", "cy@example.com"),
    ];
    let made = env.run_with_vars(&dir, "alice", &["commit", "-m", "files"], "UTC", &who);
    assert!(made.status.success(), "{made:?}");
    dir
}

fn small_files(count: usize) -> Vec<(String, Vec<u8>)> {
    (0..count)
        .map(|i| (format!("f{i}.txt"), format!("file {i}\n").into_bytes()))
        .collect()
}

const MOVE: [&str; 8] = [
    "--repo",
    "alice/moved",
    "convert",
    "--home",
    "pyn",
    "--yes",
    "--default-branch",
    "main",
];

fn sent(seen: &[Seen], method: &str, suffix: &str) -> usize {
    seen.iter()
        .filter(|s| s.method == method && s.path.ends_with(suffix))
        .count()
}

#[test]
fn a_moved_history_uploads_its_small_files_in_packs() {
    let env = start_empty();
    let dir = git_home(&env, "many", &small_files(2_100));
    env.front.record();
    let out = env.ok(&dir, "alice", &MOVE);
    assert!(out.contains("2100 files uploaded"), "{out}");
    let seen = env.front.take();
    assert_eq!(sent(&seen, "POST", "/objects/packed"), 2);
    let policy = 1;
    assert_eq!(sent(&seen, "PUT", "/objects"), policy);
    assert!(seen.len() < 50, "{} requests", seen.len());
}

#[test]
fn a_move_to_a_server_without_packs_of_objects_sends_each_file() {
    let env = start_without_packed_objects();
    let dir = git_home(&env, "older", &small_files(5));
    env.front.record();
    env.ok(&dir, "alice", &MOVE);
    let policy = 1;
    assert_eq!(sent(&env.front.take(), "PUT", "/objects"), 5 + policy);
}

#[test]
fn a_move_keeps_every_upload_within_the_part_size() {
    let env = start_empty();
    let mut files: Vec<(String, Vec<u8>)> = (0..12)
        .map(|i| (format!("f{i:02}.bin"), noise(MIB - 1000, i + 1)))
        .collect();
    files.push(("big.bin".into(), noise(12 * MIB, 99)));
    let dir = git_home(&env, "large", &files);
    env.front.cap(Some(8 * MIB));

    let err = env.fails(&dir, "alice", &MOVE);
    assert!(
        err.contains("refused a pack of files") && err.contains("upload_part_size"),
        "{err}"
    );
    let size = ["config", "set", "--global", "upload_part_size", "8MiB"];
    env.ok(&env.dir("home"), "alice", &size);
    env.front.take();
    env.ok(&dir, "alice", &MOVE);
    let seen = env.front.take();
    assert!(seen.iter().all(|s| s.status != 413), "{seen:?}");
    assert!(sent(&seen, "POST", "/objects/packed") > 1);
    assert!(chunk_puts(&seen).len() > 2);
}

#[test]
fn an_interrupted_move_goes_on_with_what_the_server_lacks() {
    let env = start_empty();
    let dir = git_home(&env, "again", &small_files(3));
    let create = ["repo", "create", "alice/moved", "--no-policy"];
    env.ok(&env.dir("home"), "alice", &create);
    env.front.fail("/objects/packed", 0, usize::MAX);
    env.fails(&dir, "alice", &MOVE);
    env.front.take();
    env.front.fail("/push", 0, usize::MAX);
    env.fails(&dir, "alice", &MOVE);
    assert_eq!(sent(&env.front.take(), "POST", "/objects/packed"), 1);

    env.front.stop_failing();
    env.ok(&dir, "alice", &MOVE);
    assert_eq!(
        sent(&env.front.take(), "POST", "/objects/packed"),
        0,
        "the server has the files"
    );
}

#[test]
fn a_commit_without_a_local_store_uploads_its_files_in_a_pack() {
    let env = start();
    env.seed("alice", "Docs/readme.txt", "hello\n", None);
    let ws = env.dir("ws");
    let to = ws.to_str().unwrap();
    let clone = ["clone", "--no-local-store", &env.source(REPO), to];
    env.ok(&env.dir("home"), "alice", &clone);
    let write = |text: &str| {
        for name in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(ws.join(name), format!("{name} {text}\n")).unwrap();
        }
    };
    env.front.fail("/objects/packed", 0, 1);
    write("staged");
    env.ok(&ws, "alice", &["add", "a.txt", "b.txt", "c.txt"]);
    env.ok(&ws, "alice", &["commit", "-m", "staged"]);
    let seen = env.front.take();
    assert_eq!(sent(&seen, "POST", "/objects/packed"), 2, "one was refused");
    assert_eq!(sent(&seen, "PUT", "/objects"), 0);

    write("named");
    let named = ["commit", "a.txt", "b.txt", "c.txt", "-m", "named"];
    env.ok(&ws, "alice", &named);
    let seen = env.front.take();
    assert_eq!(sent(&seen, "POST", "/objects/packed"), 1);
    assert_eq!(sent(&seen, "PUT", "/objects"), 0);
}
