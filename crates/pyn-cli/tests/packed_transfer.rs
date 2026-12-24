//! Clone, push, fetch and pull over packed transfer, and the same over the JSON routes against a server that does not
//! offer it.

use crate::common;

use std::path::{Path, PathBuf};

use common::{
    Env, REPO, start, start_with_upload_cap, start_without_packed, start_without_packed_objects,
};

/// Text that content-defined chunking cuts into several chunks.
fn large_text(len: usize, seed: u64) -> String {
    let mut x = seed;
    (0..len)
        .map(|_| {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (b'a' + (x >> 59) as u8) as char
        })
        .collect()
}

fn clone(env: &Env, name: &str) -> PathBuf {
    let ws = env.dir(name);
    env.ok(
        &env.dir("home"),
        "alice",
        &["clone", &env.source(REPO), ws.to_str().unwrap()],
    );
    pyn_git::canonicalize(&ws).unwrap()
}

fn commit(env: &Env, ws: &Path, files: &[(&str, &str)], message: &str) {
    for (path, text) in files {
        let target = ws.join(path);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, text).unwrap();
        env.ok(ws, "alice", &["add", path]);
    }
    env.ok(ws, "alice", &["commit", "-m", message]);
}

fn count(requests: &[String], wanted: &str) -> usize {
    requests.iter().filter(|r| r.as_str() == wanted).count()
}

fn route(tail: &str) -> String {
    format!("/v1/repos/{REPO}{tail}")
}

/// Single-file downloads: by revision for a numbered version, by content id for one without.
fn downloads_of(requests: &[String]) -> usize {
    requests
        .iter()
        .filter(|r| r.starts_with("GET ") && (r.ends_with("/content") || r.contains("/objects/")))
        .count()
}

/// Pushes small and large files from one workspace, clones them into a second and pulls a change back, checking
/// the content on each side; returns the requests each step made.
fn round_trip(env: &Env) -> [Vec<String>; 3] {
    env.seed("alice", "Docs/readme.txt", "hello\n", None);
    let ws = clone(env, "first");
    let big = large_text(6 << 20, 1546);
    let small: Vec<(String, String)> = (0..40)
        .map(|i| (format!("Source/f{i:02}.txt"), format!("file {i}\n")))
        .collect();
    let mut files: Vec<(&str, &str)> = small
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    files.push(("Source/big.txt", &big));
    commit(env, &ws, &files, "many files");
    env.take_requests();
    let out = env.ok(&ws, "alice", &["push"]);
    assert!(out.contains("main -> main"), "{out}");
    let pushed = env.take_requests();

    let other = clone(env, "second");
    let cloned = env.take_requests();
    for (path, text) in &small {
        assert_eq!(std::fs::read_to_string(other.join(path)).unwrap(), *text);
    }
    assert!(std::fs::read_to_string(other.join("Source/big.txt")).unwrap() == big);
    assert_eq!(
        std::fs::read_to_string(other.join("Docs/readme.txt")).unwrap(),
        "hello\n"
    );
    let status = env.ok(&other, "alice", &["status"]);
    assert!(status.contains("everything is up to date"), "{status}");

    commit(env, &other, &[("Source/f00.txt", "changed\n")], "change");
    env.ok(&other, "alice", &["push"]);
    env.take_requests();
    let out = env.ok(&ws, "alice", &["pull"]);
    assert!(!out.contains("Already up to date"), "{out}");
    assert_eq!(
        std::fs::read_to_string(ws.join("Source/f00.txt")).unwrap(),
        "changed\n"
    );
    [pushed, cloned, env.take_requests()]
}

#[test]
fn clone_push_and_pull_use_one_pack_each_and_chunks_for_large_files() {
    let env = start();
    let [pushed, cloned, pulled] = round_trip(&env);

    assert_eq!(
        count(&pushed, &format!("POST {}", route("/push/packed"))),
        1
    );
    assert_eq!(count(&pushed, &format!("POST {}", route("/push"))), 0);
    assert_eq!(count(&pushed, &format!("PUT {}", route("/objects"))), 0);
    assert!(count(&pushed, &format!("PUT {}", route("/objects/chunk"))) > 1);
    assert_eq!(
        count(&pushed, &format!("POST {}", route("/objects/assemble"))),
        0,
        "the pack carries the assembly"
    );

    assert_eq!(
        count(&cloned, &format!("POST {}", route("/fetch/packed"))),
        1
    );
    assert_eq!(
        downloads_of(&cloned),
        1,
        "only the large file is downloaded on its own: {cloned:?}"
    );
    assert_eq!(
        count(&cloned, &format!("GET {}", route("/files"))),
        0,
        "the pack lists the files: {cloned:?}"
    );
    assert_eq!(count(&cloned, &format!("GET {}", route("/commits"))), 0);

    assert_eq!(
        count(&pulled, &format!("POST {}", route("/fetch/packed"))),
        1
    );
    assert_eq!(count(&pulled, &format!("POST {}", route("/fetch"))), 0);
    let downloads = pulled
        .iter()
        .filter(|r| r.contains("/content") || r.contains("/objects/") || r.ends_with("/files"))
        .count();
    assert_eq!(
        downloads, 0,
        "the pull writes the file from the pack: {pulled:?}"
    );
}

/// Small files over `upload_part_size` in all: those that do not fit the push pack go up in packs of their own.
fn push_over_the_part_size(env: &Env) -> Vec<String> {
    env.seed("alice", "Docs/readme.txt", "hello\n", None);
    let ws = clone(env, "first");
    env.ok(&ws, "alice", &["config", "set", "upload_part_size", "4MiB"]);
    let texts: Vec<(String, String)> = (0..6u64)
        .map(|i| (format!("Source/part{i}.txt"), large_text(900 << 10, i)))
        .collect();
    let files: Vec<(&str, &str)> = texts
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    commit(env, &ws, &files, "over the part size");
    env.take_requests();
    env.ok(&ws, "alice", &["push"]);
    let pushed = env.take_requests();
    let other = clone(env, "second");
    for (path, text) in &texts {
        assert!(
            std::fs::read_to_string(other.join(path)).unwrap() == *text,
            "{path}"
        );
    }
    pushed
}

#[test]
fn small_files_over_the_part_size_go_up_in_packs_of_their_own() {
    let env = start();
    let pushed = push_over_the_part_size(&env);
    assert_eq!(
        count(&pushed, &format!("POST {}", route("/objects/packed"))),
        1,
        "{pushed:?}"
    );
    assert_eq!(
        count(&pushed, &format!("POST {}", route("/push/packed"))),
        1
    );
    assert_eq!(count(&pushed, &format!("PUT {}", route("/objects"))), 0);

    let env = start_without_packed_objects();
    let pushed = push_over_the_part_size(&env);
    assert!(count(&pushed, &format!("POST {}", route("/objects/packed"))) >= 1);
    assert!(
        count(&pushed, &format!("PUT {}", route("/objects"))) >= 1,
        "{pushed:?}"
    );
    assert_eq!(
        count(&pushed, &format!("POST {}", route("/push/packed"))),
        1
    );
}

#[test]
fn against_a_server_without_packed_transfer_the_json_routes_are_used() {
    let env = start_without_packed();
    let [pushed, cloned, pulled] = round_trip(&env);
    let all: Vec<_> = pushed.iter().chain(&cloned).chain(&pulled).collect();
    assert!(all.iter().all(|r| !r.ends_with("/packed")), "{all:?}");

    assert_eq!(count(&pushed, &format!("POST {}", route("/push"))), 1);
    assert!(count(&pushed, &format!("PUT {}", route("/objects"))) >= 40);
    assert_eq!(downloads_of(&cloned), 42, "one download per file");
    assert_eq!(count(&pulled, &format!("POST {}", route("/fetch"))), 1);
}

#[test]
fn a_refusal_part_way_through_a_streamed_push_reaches_the_person() {
    let env = start_with_upload_cap(1 << 20);
    env.seed("alice", "Docs/readme.txt", "hello\n", None);
    let ws = clone(&env, "first");
    let texts: Vec<(String, String)> = (0..4u64)
        .map(|i| (format!("Source/part{i}.txt"), large_text(600 << 10, i)))
        .collect();
    let files: Vec<(&str, &str)> = texts
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    commit(&env, &ws, &files, "over the upload cap");
    let err = env.fails(&ws, "alice", &["push"]);
    assert!(err.contains("(storage limit)"), "{err}");
    assert!(!err.contains("error sending request"), "{err}");
}
