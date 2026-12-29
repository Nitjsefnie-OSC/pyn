//! `pyn convert --home pyn`: a git home repository moves to a repository on a pyn server with its history, against an
//! in-process server. Real git builds the fixtures and checks the round trip, for semantics only.

use crate::common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::{Env, start_empty, start_with_accounts, start_without_empty_commits};
use pyn_proto as api;

pub(crate) const NEW: &str = "alice/moved";

pub(crate) fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new(crate::gitsrv::program("git"))
        .arg("-C")
        .arg(dir)
        .args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Ann")
        .env("GIT_AUTHOR_EMAIL", "ann@example.com")
        .env("GIT_COMMITTER_NAME", "Cy")
        .env("GIT_COMMITTER_EMAIL", "cy@example.com")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn write(dir: &Path, path: &str, bytes: &[u8]) {
    let file = dir.join(path);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, bytes).unwrap();
}

pub(crate) fn commit(dir: &Path, path: &str, bytes: &[u8], message: &str) {
    write(dir, path, bytes);
    git(dir, &["add", path]);
    git(dir, &["commit", "-q", "-m", message]);
}

/// A repository on `master` with a feature branch, a merge, a branch merged and deleted, a binary file and a tag.
fn fixture(env: &Env, format: &str) -> PathBuf {
    let dir = env.dir(&format!("git-{format}"));
    git(
        &dir,
        &[
            "init",
            "-q",
            "-b",
            "master",
            &format!("--object-format={format}"),
        ],
    );
    commit(&dir, "src/a.txt", b"one\n", "first");
    commit(
        &dir,
        "assets/m.bin",
        &(0..=255u8).collect::<Vec<_>>(),
        "binary",
    );
    git(&dir, &["checkout", "-q", "-b", "feature"]);
    commit(&dir, "src/a.txt", b"one\ntwo\n", "a on feature");
    git(&dir, &["checkout", "-q", "master"]);
    git(&dir, &["checkout", "-q", "-b", "side"]);
    commit(&dir, "src/side.txt", b"side\n", "side work");
    git(&dir, &["checkout", "-q", "master"]);
    commit(&dir, "src/b.txt", b"bee\n", "b on master");
    git(
        &dir,
        &["merge", "-q", "--no-ff", "-m", "bring in side", "side"],
    );
    git(&dir, &["branch", "-q", "-d", "side"]);
    commit(&dir, "src/c.txt", b"after\n", "after the merge");
    git(&dir, &["tag", "v1"]);
    dir
}

pub(crate) fn convert(env: &Env, dir: &Path, extra: &[&str]) -> std::process::Output {
    let mut args = vec!["--repo", NEW, "convert", "--home", "pyn", "--yes"];
    args.extend(extra);
    env.run(dir, "alice", &args)
}

/// Renames `master`, the branch the fixture is on, to `main`.
const AS_MAIN: [&str; 4] = ["--default-branch", "main", "--default-from", "master"];
/// Takes the repository's own `main`.
pub(crate) const MAIN: [&str; 2] = ["--default-branch", "main"];

pub(crate) fn ok(out: &std::process::Output) -> String {
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn get<T: serde::de::DeserializeOwned>(env: &Env, route: &str) -> T {
    reqwest::blocking::Client::new()
        .get(format!("{}{route}", env.url))
        .header("x-pyn-user", "alice")
        .send()
        .unwrap()
        .json()
        .unwrap()
}

pub(crate) fn server_heads(env: &Env, repo: &str) -> BTreeMap<String, String> {
    let page: api::BranchPage = get(env, &format!("/v1/repos/{repo}/branches?limit=200"));
    page.branches
        .into_iter()
        .filter_map(|b| b.commit.map(|c| (b.name, c)))
        .collect()
}

/// Every commit id the server holds, from a full fetch.
fn server_commits(env: &Env, repo: &str) -> BTreeMap<String, Vec<u8>> {
    let client = reqwest::blocking::Client::new();
    let (mut out, mut cursor) = (BTreeMap::new(), None);
    loop {
        let page: api::FetchResponse = client
            .post(format!("{}/v1/repos/{repo}/fetch", env.url))
            .header("x-pyn-user", "alice")
            .json(&api::FetchRequest {
                cursor: cursor.take(),
                ..Default::default()
            })
            .send()
            .unwrap()
            .json()
            .unwrap();
        for c in page.commits {
            out.insert(c.id, STANDARD.decode(c.data).unwrap());
        }
        match page.next {
            Some(n) => cursor = Some(n),
            None => return out,
        }
    }
}

fn lines(text: &str) -> Vec<String> {
    text.lines().map(str::to_string).collect()
}

#[allow(dead_code)]
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if e.file_type().unwrap().is_dir() {
                stack.push(p);
            } else {
                out.insert(p.clone(), std::fs::read(&p).unwrap_or_default());
            }
        }
    }
    out
}

#[test]
fn a_sha256_repository_keeps_every_commit_id() {
    let env = start_empty();
    let dir = fixture(&env, "sha256");
    let ids = lines(&git(&dir, &["log", "--all", "--format=%H"]));
    let out = ok(&convert(
        &env,
        &dir,
        &[&AS_MAIN[..], &["--exclusive", "assets/"]].concat(),
    ));
    assert!(out.contains("converted"), "{out}");

    let heads = server_heads(&env, NEW);
    assert_eq!(
        heads.keys().cloned().collect::<Vec<_>>(),
        ["feature", "main"]
    );
    assert_eq!(
        heads["feature"],
        git(&dir, &["rev-parse", "feature"]).trim()
    );
    let held = server_commits(&env, NEW);
    for id in &ids {
        assert!(held.contains_key(id), "commit {id} is not on the server");
    }
    // the policy commit and the conversion of the files it makes exclusive sit on top of the old master
    let tip = git(&dir, &["rev-parse", "master"]);
    assert_ne!(heads["main"], tip.trim());
    assert_eq!(held.len(), ids.len() + 2);
    let policy = get_file(&env, ".pyn/pyn.toml");
    assert!(policy.contains("assets/"), "{policy}");
    assert!(
        dir.join("assets/m.bin")
            .metadata()
            .unwrap()
            .permissions()
            .readonly()
    );
    assert_eq!(
        std::fs::read_to_string(dir.join(".pyn/pyn.toml")).unwrap(),
        policy
    );
}

fn get_file(env: &Env, path: &str) -> String {
    let client = reqwest::blocking::Client::new();
    client
        .get(format!("{}/v1/repos/{NEW}/content", env.url))
        .header("x-pyn-user", "alice")
        .query(&[("path", path)])
        .send()
        .unwrap()
        .text()
        .unwrap()
}

#[test]
fn a_sha1_repository_is_rehashed_and_survives_the_round_trip() {
    let env = start_empty();
    let dir = fixture(&env, "sha1");
    let before = git(
        &dir,
        &["log", "--all", "--format=%an|%ae|%at|%cn|%ce|%ct|%s"],
    );
    let old_tip_tree: String = git(&dir, &["ls-tree", "-r", "master"]);
    let status = git(&dir, &["status", "--porcelain"]);
    let unchanged = |dir: &Path| {
        git(dir, &["status", "--porcelain"])
            .lines()
            .filter(|l| !l.ends_with(".pyn/"))
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    let out = ok(&convert(&env, &dir, &AS_MAIN));
    assert!(out.contains("workspace on 'main'"), "{out}");

    let heads = server_heads(&env, NEW);
    assert!(!heads.values().any(|h| h.len() == 40));
    assert_eq!(held_len(&env), lines(&before).len() + 1);
    assert_eq!(unchanged(&dir), lines(&status));
    assert_eq!(
        git(&dir, &["rev-parse", "--show-object-format"]).trim(),
        "sha1"
    );
    git(&dir, &["fsck", "--strict"]);
    assert_eq!(
        std::fs::read_to_string(dir.join(".pyn/local_only/repo.toml")).unwrap(),
        "repo_tool = \"pyn\"\n"
    );

    // back to a git home; the old .git is moved aside first
    std::fs::rename(dir.join(".git"), dir.join(".git.orig")).unwrap();
    ok(&env.run(&dir, "alice", &["convert", "--home", "git", "--yes"]));
    assert_eq!(
        git(&dir, &["rev-parse", "--show-object-format"]).trim(),
        "sha256"
    );
    git(&dir, &["fsck", "--strict"]);
    let after = git(
        &dir,
        &["log", "--all", "--format=%an|%ae|%at|%cn|%ce|%ct|%s"],
    );
    let got: BTreeSet<String> = lines(&after).into_iter().collect();
    let want: BTreeSet<String> = lines(&before).into_iter().collect();
    let extra: Vec<&String> = got.difference(&want).collect();
    assert_eq!(extra.len(), 1, "{extra:?}");
    assert!(extra[0].ends_with("|Initial policy"));
    assert!(want.is_subset(&got));
    // the tree of the old master is the new main without the policy file
    let new_tree = git(&dir, &["ls-tree", "-r", "--name-only", "main"]);
    let old_names: Vec<String> = old_tip_tree
        .lines()
        .map(|l| l.split('\t').nth(1).unwrap().to_string())
        .collect();
    let mut new_names = lines(&new_tree);
    new_names.retain(|n| n != ".pyn/pyn.toml");
    assert_eq!(new_names, old_names);
    for name in &old_names {
        assert_eq!(
            git(&dir, &["show", &format!("main:{name}")]),
            String::from_utf8_lossy(&std::fs::read(dir.join(name)).unwrap()),
        );
    }
}

fn held_len(env: &Env) -> usize {
    server_commits(env, NEW).len()
}

pub(crate) fn refused(env: &Env, dir: &Path, code: i32, needle: &str) {
    let before = snapshot(dir);
    let out = convert(env, dir, &MAIN);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(code), "{err}");
    assert!(err.contains(needle), "{err}");
    assert_eq!(snapshot(dir), before);
    let probe = reqwest::blocking::Client::new()
        .get(format!("{}/v1/repos/{NEW}/branches", env.url))
        .header("x-pyn-user", "alice")
        .send()
        .unwrap();
    assert_eq!(probe.status().as_u16(), 404, "the repository was created");
}

pub(crate) fn plain(env: &Env, name: &str) -> PathBuf {
    let dir = env.dir(name);
    git(&dir, &["init", "-q", "-b", "main"]);
    commit(&dir, "a.txt", b"a\n", "first");
    dir
}

#[test]
fn what_the_server_does_not_store_is_refused_before_anything_changes() {
    let env = start_empty();
    let sub = plain(&env, "submodule");
    let id = "1".repeat(40);
    git(
        &sub,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{id},vendor"),
        ],
    );
    git(&sub, &["commit", "-q", "-m", "submodule"]);
    refused(&env, &sub, 128, "submodule entry 'vendor'");

    let octopus = plain(&env, "octopus");
    for b in ["one", "two", "three"] {
        git(&octopus, &["checkout", "-q", "-b", b, "main"]);
        commit(&octopus, &format!("{b}.txt"), b.as_bytes(), b);
    }
    git(&octopus, &["checkout", "-q", "main"]);
    git(
        &octopus,
        &["merge", "-q", "-m", "octopus", "one", "two", "three"],
    );
    refused(&env, &octopus, 128, "merge of 3 parents");

    let roots = plain(&env, "roots");
    git(&roots, &["checkout", "-q", "--orphan", "other"]);
    commit(&roots, "b.txt", b"b\n", "second root");
    git(&roots, &["checkout", "-q", "main"]);
    refused(&env, &roots, 128, "2 root commits");

    let detached = plain(&env, "detached");
    git(&detached, &["checkout", "-q", "--detach"]);
    refused(&env, &detached, 128, "HEAD is detached");

    let busy = plain(&env, "busy");
    std::fs::write(busy.join(".git/MERGE_HEAD"), "0".repeat(40)).unwrap();
    refused(&env, &busy, 128, "MERGE_HEAD");
}

/// A history whose root, a later commit and a branch of its own change no file.
fn with_empty_commits(env: &Env) -> PathBuf {
    let dir = env.dir("empties");
    git(
        &env.dir("home"),
        &["init", "-q", "-b", "main", dir.to_str().unwrap()],
    );
    git(&dir, &["commit", "-q", "--allow-empty", "-m", "start"]);
    commit(&dir, "src/a.txt", b"one\n", "first");
    git(
        &dir,
        &["commit", "-q", "--allow-empty", "-m", "build again"],
    );
    git(&dir, &["checkout", "-q", "-b", "topic"]);
    git(&dir, &["commit", "-q", "--allow-empty", "-m", "on topic"]);
    git(&dir, &["checkout", "-q", "main"]);
    dir
}

#[test]
fn a_history_with_commits_that_change_no_file_is_converted_whole() {
    let env = start_empty();
    let dir = with_empty_commits(&env);
    let want = lines(&git(&dir, &["log", "--all", "--format=%s"]));
    ok(&convert(&env, &dir, &MAIN));
    let held: BTreeSet<String> = server_commits(&env, NEW)
        .values()
        .map(|raw| {
            let text = String::from_utf8_lossy(raw);
            text.trim_end().rsplit('\n').next().unwrap().to_string()
        })
        .collect();
    assert!(want.iter().all(|s| held.contains(s)), "{held:?}");
    env.ok(&dir, "alice", &["verify"]);
}

#[test]
fn a_server_that_does_not_take_empty_commits_is_refused_before_anything_is_sent() {
    let env = start_without_empty_commits();
    let dir = with_empty_commits(&env);
    refused(&env, &dir, 128, "change no file");
}

#[test]
fn it_asks_first_and_needs_a_repository_and_a_git_home() {
    let env = start_empty();
    let dir = plain(&env, "ask");
    let before = snapshot(&dir);
    let out = env.run(
        &dir,
        "alice",
        &[&["--repo", NEW, "convert", "--home", "pyn"][..], &MAIN].concat(),
    );
    assert_eq!(out.status.code(), Some(128));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("no terminal") && err.contains("--yes") && err.contains("tags"),
        "{err}"
    );
    assert_eq!(snapshot(&dir), before);

    let out = env.run(&dir, "alice", &["convert", "--home", "pyn", "--yes"]);
    assert_eq!(out.status.code(), Some(129));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--repo owner/name"));

    let out = env.run(
        &env.dir("nogit"),
        "alice",
        &["--repo", NEW, "convert", "--home", "pyn", "--yes"],
    );
    assert_eq!(out.status.code(), Some(128));
    assert!(String::from_utf8_lossy(&out.stderr).contains("this is not one"));
    assert_eq!(snapshot(&dir), before);
}

#[test]
fn a_repository_with_history_is_never_merged_into_and_an_empty_one_is_filled() {
    let env = start_empty();
    let first = plain(&env, "first");
    ok(&convert(&env, &first, &MAIN));
    let second = plain(&env, "second");
    let before = snapshot(&second);
    let out = convert(&env, &second, &MAIN);
    assert_eq!(out.status.code(), Some(128));
    assert!(String::from_utf8_lossy(&out.stderr).contains("already has history"));
    assert_eq!(snapshot(&second), before);

    let env = common::start();
    let dir = plain(&env, "into-existing");
    let out = env.run(
        &dir,
        "alice",
        &[
            "--repo",
            common::REPO,
            "convert",
            "--home",
            "pyn",
            "--yes",
            "--default-branch",
            "main",
        ],
    );
    ok(&out);
    assert_eq!(server_heads(&env, common::REPO).len(), 1);
}

#[test]
fn the_folder_works_as_a_pyn_home_afterwards() {
    let env = start_empty();
    let dir = fixture(&env, "sha256");
    ok(&convert(
        &env,
        &dir,
        &[&AS_MAIN[..], &["--exclusive", "assets/"]].concat(),
    ));
    let status = env.ok(&dir, "alice", &["status"]);
    assert!(
        status.contains("On branch master") || status.contains("On branch main"),
        "{status}"
    );
    assert!(
        !status.contains(".git/") && !status.contains("untracked"),
        "{status}"
    );
    env.ok(&dir, "alice", &["fetch"]);
    let branch = env.ok(&dir, "alice", &["branch", "-a"]);
    assert!(branch.contains("feature"), "{branch}");
    let log = env.ok(&dir, "alice", &["log"]);
    assert!(log.contains("after the merge"), "{log}");

    write(&dir, "src/c.txt", b"changed\n");
    env.ok(
        &dir,
        "alice",
        &["commit", "src/c.txt", "-m", "edit on the server"],
    );
    env.ok(&dir, "alice", &["push"]);
    assert!(
        env.ok(&dir, "alice", &["log"])
            .contains("edit on the server")
    );

    let binary = dir.join("assets/m.bin");
    assert!(binary.metadata().unwrap().permissions().readonly());
    env.ok(&dir, "alice", &["lock", "assets/m.bin"]);
    let mut perms = binary.metadata().unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    std::fs::set_permissions(&binary, perms).unwrap();
    std::fs::write(&binary, b"new bytes").unwrap();
    env.ok(
        &dir,
        "alice",
        &["commit", "assets/m.bin", "-m", "edit the binary"],
    );
    env.ok(&dir, "alice", &["push"]);
}

pub(crate) fn fast_import(dir: &Path, stream: &str) {
    feed(dir, &["fast-import", "--quiet"], stream);
}

/// git with `input` on its standard input.
pub(crate) fn feed(dir: &Path, args: &[&str], input: &str) {
    use std::io::Write;
    let mut child = Command::new(crate::gitsrv::program("git"))
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
}

#[test]
fn a_long_history_goes_in_several_pushes() {
    let env = start_empty();
    let dir = env.dir("long");
    git(&dir, &["init", "-q", "-b", "main"]);
    let mut stream = String::new();
    for n in 1..=2100 {
        let body = format!("{n}\n");
        stream.push_str(&format!(
            "commit refs/heads/main\nmark :{n}\ncommitter C <c@x> {n} +0000\ndata 2\nc\nM 100644 inline f.txt\ndata {}\n{body}\n",
            body.len()
        ));
    }
    stream.push_str("commit refs/heads/side\ncommitter C <c@x> 5000 +0000\ndata 5\nside\nfrom :100\nM 100644 inline g.txt\ndata 2\ng\n\n");
    stream.push_str("commit refs/heads/main\ncommitter C <c@x> 6000 +0000\ndata 6\nmerge\nmerge refs/heads/side\nM 100644 inline h.txt\ndata 2\nh\n\n");
    fast_import(&dir, &stream);
    git(&dir, &["checkout", "-q", "-f", "main"]);
    let count = lines(&git(&dir, &["rev-list", "--all"])).len();
    assert_eq!(count, 2102);
    ok(&convert(&env, &dir, &MAIN));
    assert_eq!(held_len(&env), count + 1);
    let heads = server_heads(&env, NEW);
    assert_eq!(heads.len(), 2);
}

#[test]
fn a_policy_the_server_refuses_is_refused_before_anything_is_sent() {
    let env = start_empty();
    let dir = plain(&env, "bad-policy");
    for bad in [
        "this is [not toml",
        "[meta]\ndefault = \"shared\"\nlocks = 3\n",
    ] {
        write(&dir, POLICY, bad.as_bytes());
        refused(
            &env,
            &dir,
            128,
            "the server would refuse the .pyn/pyn.toml in the folder",
        );
    }
    assert!(!dir.join(".pyn/local_only/state/files.toml").exists());
    assert!(!dir.join(".pyn/local_only/config.toml").exists());
    assert!(
        env.ok(&dir, "alice", &["log", "--oneline"])
            .contains("first")
    );
}

#[test]
fn a_move_stopped_before_its_policy_says_nothing_is_locked_and_how_to_fix_it() {
    let env = common::start_default_server();
    let dir = env.dir("art");
    git(&dir, &["init", "-q", "-b", "main"]);
    commit(&dir, "hero.png", b"\x89PNG1", "art");
    env.front.fail("/checkin", 0, 9);
    let out = convert(&env, &dir, &MAIN);
    env.front.stop_failing();
    assert_eq!(out.status.code(), Some(128));
    let err = String::from_utf8_lossy(&out.stderr);
    let clone = format!("pyn clone {}/{NEW}", env.url);
    let delete = format!("repo delete {NEW}");
    assert!(err.contains(&clone) && err.contains(&delete), "{err}");

    // what the message says to do
    let fixed = env.dir("fixed");
    let source = format!("{}/{NEW}", env.url);
    env.ok(
        &env.dir("home"),
        "alice",
        &["clone", &source, fixed.to_str().unwrap()],
    );
    write(
        &fixed,
        POLICY,
        pyn_core::rules::DEFAULT_INITIAL_POLICY.as_bytes(),
    );
    env.ok(&fixed, "alice", &["add", POLICY]);
    env.ok(&fixed, "alice", &["commit", "-m", "policy"]);
    env.ok(&fixed, "alice", &["push"]);
    let active: api::ActivePolicy = get(&env, &format!("/v1/repos/{NEW}/policy"));
    assert_eq!(active.source, api::PolicySource::File);
    assert!(
        active
            .rules
            .iter()
            .any(|r| r.mode == api::PolicyMode::Exclusive)
    );
}

/// A commit on top of HEAD with exactly `message` as the message bytes, written the way a web squash merge does.
fn raw_commit(dir: &Path, file: &str, message: &str) {
    write(dir, file, b"x\n");
    git(dir, &["add", file]);
    let tree = git(dir, &["write-tree"]).trim().to_string();
    let parent = git(dir, &["rev-parse", "HEAD"]).trim().to_string();
    let body = format!(
        "tree {tree}\nparent {parent}\nauthor Ann <ann@example.com> 1700000000 +0000\ncommitter Cy <cy@example.com> 1700000000 +0000\n\n{message}"
    );
    commit_raw(dir, &body);
}

/// Writes `body` as a commit object and moves HEAD to it.
pub(crate) fn commit_raw(dir: &Path, body: &str) {
    let mut child = Command::new(crate::gitsrv::program("git"))
        .arg("-C")
        .arg(dir)
        .args(["hash-object", "-t", "commit", "-w", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(&mut child.stdin.take().unwrap(), body.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    let id = String::from_utf8(out.stdout).unwrap().trim().to_string();
    git(dir, &["reset", "-q", "--hard", &id]);
}

#[test]
fn a_message_without_a_final_newline_is_converted_with_one() {
    let env = start_empty();
    let dir = plain(&env, "squashed");
    raw_commit(&dir, "b.txt", "Add b (#7)\n\nbody text");
    let out = ok(&convert(&env, &dir, &MAIN));
    assert!(out.contains("converted"), "{out}");
    let messages: Vec<String> = server_commits(&env, NEW)
        .values()
        .map(|raw| {
            let text = String::from_utf8(raw.clone()).unwrap();
            text.split_once("\n\n").unwrap().1.to_string()
        })
        .collect();
    assert!(
        messages.contains(&"Add b (#7)\n\nbody text\n".to_string()),
        "{messages:?}"
    );
}

#[test]
fn a_history_past_the_storage_limit_is_refused_before_the_repository_is_created() {
    let env = start_with_accounts(&["alice"]);
    let dir = plain(&env, "big");
    commit(&dir, "big.bin", &[7u8; 4096], "big");
    let set = env.run(
        &dir,
        "root",
        &["admin", "limits", "set", "alice", "--storage", "2K"],
    );
    ok(&set);
    refused(&env, &dir, 128, "does not fit alice's storage limit");
}

#[test]
fn a_move_counts_its_work_only_for_a_terminal() {
    let env = start_with_accounts(&["alice"]);
    let limit = ["admin", "limits", "set", "alice", "--storage", "1M"];
    env.ok(&env.dir("root"), "root", &limit);
    let moved = |name: &str, setting: &str| {
        let dir = env.dir(name);
        let run = |args: &[&str]| {
            let vars = [
                ("GIT_AUTHOR_NAME", "Ann"),
                ("GIT_AUTHOR_EMAIL", "ann@example.com"),
                ("GIT_COMMITTER_NAME", "Cy"),
                ("GIT_COMMITTER_EMAIL", "cy@example.com"),
                ("PYN_TEST_CONVERT", setting),
            ];
            let out = env.run_with_vars(&dir, "alice", args, "UTC", &vars);
            ok(&out);
            String::from_utf8_lossy(&out.stderr).into_owned()
        };
        run(&["init-git", "-b", "main"]);
        for (path, message) in [("a.txt", "first"), ("b.txt", "second")] {
            write(&dir, path, path.as_bytes());
            run(&["add", path]);
            run(&["commit", "-m", message]);
        }
        let repo = format!("alice/{name}");
        let mut args = vec!["--repo", &repo, "convert", "--home", "pyn", "--yes"];
        args.extend(MAIN);
        run(&args)
    };

    let shown = moved("counted", "progress");
    let mut rest = shown.as_str();
    for done in [
        "Reading commits: 100% (2/2), done.\n",
        "Checking file sizes: 100% (2/2), done.\n",
        "Uploading files: 100% (2/2), done.\n",
        "Pushing commits: 100% (2/2), done.\n",
    ] {
        let (_, after) = rest.split_once(done).expect(&shown);
        rest = after;
    }

    let silent = moved("silent", "");
    assert!(!silent.contains('%'), "{silent}");
}

#[test]
fn tags_move_with_their_commits_and_what_stays_is_listed_first() {
    let env = start_empty();
    let dir = env.dir("tagged");
    let run = |args: &[&str]| {
        let vars = [
            ("GIT_AUTHOR_NAME", "Ann"),
            ("GIT_AUTHOR_EMAIL", "ann@example.com"),
            ("GIT_COMMITTER_NAME", "Cy"),
            ("GIT_COMMITTER_EMAIL", "cy@example.com"),
        ];
        env.run_with_vars(&dir, "alice", args, "UTC", &vars)
    };
    let on = |args: &[&str]| ok(&run(args));
    let commit = |path: &str, message: &str| {
        write(&dir, path, path.as_bytes());
        on(&["add", path]);
        on(&["commit", "-m", message]);
    };
    on(&["init-git", "-b", "main"]);
    commit("a.txt", "first");
    on(&["tag", "light"]);
    commit("b.txt", "second");
    on(&["tag", "-m", "release one", "-m", "with more", "rel/1"]);
    on(&["tag", "-m", "of a tag", "nested", "rel/1"]);
    on(&["tag", "-m", "late", "old", "light"]);
    on(&["switch", "-c", "gone"]);
    commit("c.txt", "third");
    on(&["tag", "stray"]);
    on(&["switch", "main"]);
    on(&["branch", "-D", "gone"]);
    let long = "x".repeat(201);
    on(&["tag", &long]);
    let repo = pyn_gitwork::Repo::open(&dir, None, None).unwrap();
    let head = repo.head_commit().unwrap().unwrap();
    let tree = repo.commit(&head).unwrap().tree;
    repo.refs().update("refs/tags/tree", &tree).unwrap();
    let signed = pyn_object::Tag {
        object: head,
        kind: pyn_object::Kind::Commit,
        name: b"signed".to_vec(),
        tagger: Some(repo.commit(&head).unwrap().committer),
        message:
            b"signed one\n-----BEGIN PGP SIGNATURE-----\n\nabcd\n-----END PGP SIGNATURE-----\n"
                .to_vec(),
    };
    let body = signed.encode(repo.algorithm()).unwrap();
    let signed = repo.objects().write(pyn_object::Kind::Tag, &body).unwrap();
    repo.refs().update("refs/tags/signed", &signed).unwrap();

    let asked = [&["--repo", NEW, "convert", "--home", "pyn"][..], &MAIN].concat();
    let out = run(&asked);
    assert_eq!(out.status.code(), Some(128));
    let text = String::from_utf8_lossy(&out.stderr).into_owned();
    let refused = format!("  {long}: the server takes no tag of this name");
    let stays: [&str; 3] = [
        "  stray: it is on commit ",
        "  tree: it is on a tree, not on a commit",
        &refused,
    ];
    for said in ["makes 5 tags", "(4 here)", "signatures (1)"]
        .iter()
        .chain(&stays)
    {
        assert!(text.contains(said), "{said}: {text}");
    }
    assert_eq!(get_status(&env, &format!("/v1/repos/{NEW}")), 404);

    let out = on(&[&asked[..], &["--yes"]].concat());
    for said in [" 5 tags,"].iter().chain(&stays) {
        assert!(out.contains(said), "{said}: {out}");
    }
    let tags: Vec<api::Tag> = get(&env, &format!("/v1/repos/{NEW}/tags"));
    let held: Vec<(String, Option<String>, String)> = tags
        .into_iter()
        .map(|t| {
            let at: api::Commit = get(&env, &format!("/v1/repos/{NEW}/commits/{}", t.commit));
            (t.name, t.message, at.message.trim_end().to_string())
        })
        .collect();
    let want = [
        ("light", None, "first"),
        ("nested", Some("of a tag"), "second"),
        ("old", Some("late"), "first"),
        ("rel/1", Some("release one\n\nwith more"), "second"),
        ("signed", Some("signed one"), "second"),
    ]
    .map(|(name, message, at)| (name.to_string(), message.map(String::from), at.to_string()));
    assert_eq!(held, want);
    assert_eq!(on(&["tag"]), "light\nnested\nold\nrel/1\nsigned\n");

    // and back again
    drop(repo);
    std::fs::rename(dir.join(".git"), dir.join(".git.orig")).unwrap();
    on(&["convert", "--home", "git", "--yes"]);
    let repo = pyn_gitwork::Repo::open(&dir, None, None).unwrap();
    let mut back = Vec::new();
    for (full, id) in repo.refs().list("refs/tags/").unwrap() {
        let object = repo.objects().read(&id).unwrap();
        let (at, message) = match object.kind {
            pyn_object::Kind::Commit => (id, None),
            _ => {
                let tag = pyn_object::Tag::parse(repo.algorithm(), &object.data).unwrap();
                let text = String::from_utf8(tag.message).unwrap();
                (tag.object, Some(text.trim_end().to_string()))
            }
        };
        let subject = String::from_utf8(repo.commit(&at).unwrap().message).unwrap();
        back.push((
            full.replace("refs/tags/", ""),
            message,
            subject.trim_end().to_string(),
        ));
    }
    assert_eq!(back, want);
}

#[test]
fn a_move_with_tags_makes_no_local_store_when_it_is_off() {
    let env = start_empty();
    let dir = fixture(&env, "sha1");
    let off = ["config", "set", "--global", "local_store", "false"];
    ok(&env.run(&env.dir("home"), "alice", &off));
    let args = [
        &["--repo", NEW, "convert", "--home", "pyn", "--yes"][..],
        &AS_MAIN,
    ]
    .concat();
    let out = ok(&env.run(&dir, "alice", &args));
    assert!(out.contains(" 1 tags,"), "{out}");
    assert!(!dir.join(".pyn/local_only/store").exists());
}

#[test]
fn a_server_error_on_one_tag_leaves_the_other_tags_to_move() {
    let env = start_empty();
    let dir = fixture(&env, "sha1");
    git(&dir, &["tag", "broken"]);
    git(&dir, &["tag", "z"]);
    let proxy = crate::convert_home::proxy(&env.url, "\"name\":\"broken\"");
    proxy.fail.store(true, std::sync::atomic::Ordering::SeqCst);

    let mut args = vec!["--server", proxy.url.as_str(), "--repo", NEW];
    args.extend(["convert", "--home", "pyn", "--yes"]);
    args.extend(AS_MAIN);
    let out = ok(&env.run(&dir, "alice", &args));
    assert!(out.contains(" 2 tags,"), "{out}");
    assert!(out.contains("  broken: the server refused it"), "{out}");
    let tags: Vec<api::Tag> = get(&env, &format!("/v1/repos/{NEW}/tags"));
    let names: Vec<_> = tags.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["v1", "z"]);
}

#[test]
fn an_empty_message_is_refused_before_the_repository_is_created() {
    let env = start_empty();
    let dir = plain(&env, "blank");
    raw_commit(&dir, "b.txt", "");
    refused(&env, &dir, 128, "its message is empty");
}

#[test]
fn a_default_server_takes_a_history_with_files_the_starter_policy_locks() {
    let env = common::start_default_server();
    let dir = env.dir("art");
    git(&dir, &["init", "-q", "-b", "master"]);
    commit(&dir, "src/a.txt", b"one\n", "first");
    commit(&dir, "art/hero.png", b"\x89PNG1", "art");
    commit(&dir, "art/hero.png", b"\x89PNG2", "new art");
    git(&dir, &["checkout", "-q", "-b", "feature"]);
    commit(&dir, "art/hero.png", b"\x89PNG3", "art on a branch");
    git(&dir, &["checkout", "-q", "master"]);

    let out = ok(&convert(&env, &dir, &AS_MAIN));
    let stranded = lines(&out)
        .into_iter()
        .find(|l| l.starts_with("feature") && l.ends_with("art/hero.png"));
    assert!(stranded.is_some(), "{out}");

    assert!(server_heads(&env, NEW).contains_key("feature"));
    let policy = get_file(&env, ".pyn/pyn.toml");
    assert_eq!(policy, pyn_core::rules::DEFAULT_INITIAL_POLICY);
    assert!(
        dir.join("art/hero.png")
            .metadata()
            .unwrap()
            .permissions()
            .readonly()
    );
    std::fs::remove_file(dir.join("art/hero.png")).unwrap();
    write(&dir, "art/hero.png", b"\x89PNG4");
    env.ok(&dir, "alice", &["commit", "art/hero.png", "-m", "unlocked"]);
    let refused = env.run(&dir, "alice", &["push"]);
    assert!(!refused.status.success());
    let err = String::from_utf8_lossy(&refused.stderr);
    assert!(err.contains("lock"), "{err}");
}

#[test]
fn branches_forked_before_the_history_added_its_policy_are_moved() {
    let env = common::start_default_server();
    let dir = env.dir("art");
    git(
        &dir,
        &["init", "-q", "-b", "main", "--object-format=sha256"],
    );
    commit(&dir, "hero.png", b"\x89PNG1", "art");
    git(&dir, &["checkout", "-q", "-b", "old"]);
    commit(&dir, "hero.png", b"\x89PNG2", "art on a branch");
    // a branch that merges the policy in later, and one merged back and deleted
    git(&dir, &["checkout", "-q", "-b", "updated", "main"]);
    commit(&dir, "villain.png", b"\x89PNG3", "more art");
    git(&dir, &["checkout", "-q", "-b", "gone", "main"]);
    commit(&dir, "extra.png", b"\x89PNG4", "extra art");
    git(&dir, &["checkout", "-q", "main"]);
    commit(
        &dir,
        ".pyn/pyn.toml",
        pyn_core::rules::DEFAULT_INITIAL_POLICY.as_bytes(),
        "add the policy",
    );
    git(&dir, &["checkout", "-q", "updated"]);
    git(&dir, &["merge", "-q", "--no-ff", "-m", "update", "main"]);
    git(&dir, &["checkout", "-q", "main"]);
    let tips: BTreeMap<String, String> = ["gone", "old", "updated"]
        .iter()
        .map(|b| {
            (
                b.to_string(),
                git(&dir, &["rev-parse", b]).trim().to_string(),
            )
        })
        .collect();

    ok(&convert(&env, &dir, &MAIN));

    let mut heads = server_heads(&env, NEW);
    assert!(heads.remove("main").is_some());
    assert_eq!(heads, tips);
    let active: api::ActivePolicy = get(&env, &format!("/v1/repos/{NEW}/policy"));
    assert_eq!(active.source, api::PolicySource::File);
}

#[test]
fn an_existing_empty_repository_takes_files_it_does_not_have_without_locks() {
    let env = common::start_default_server();
    env.ok(
        &env.dir("home"),
        "alice",
        &["repo", "create", NEW, "--no-policy"],
    );
    let dir = env.dir("art");
    git(&dir, &["init", "-q", "-b", "main"]);
    commit(&dir, "hero.png", b"\x89PNG", "art");
    commit(&dir, "villain.png", b"\x89PNG2", "new art");
    ok(&convert(&env, &dir, &MAIN));
    assert_eq!(server_heads(&env, NEW).len(), 1);
}

#[test]
fn an_empty_repository_with_another_default_branch_receives_the_checked_out_branch_there() {
    let env = start_empty();
    env.ok(
        &env.dir("home"),
        "alice",
        &[
            "repo",
            "create",
            NEW,
            "--no-policy",
            "--default-branch",
            "trunk",
        ],
    );
    let dir = fixture(&env, "sha256");
    ok(&convert(
        &env,
        &dir,
        &["--default-branch", "trunk", "--default-from", "master"],
    ));
    let page: api::BranchPage = get(&env, &format!("/v1/repos/{NEW}/branches"));
    let names: Vec<_> = page
        .branches
        .iter()
        .map(|b| (b.name.as_str(), b.default))
        .collect();
    assert_eq!(names, [("trunk", true), ("feature", false)]);
    assert_eq!(
        env.ok(&dir, "alice", &["branch", "--show-current"]),
        "trunk\n"
    );
}

/// The server's branches, the default first.
fn listed(env: &Env, repo: &str) -> Vec<(String, bool)> {
    let page: api::BranchPage = get(env, &format!("/v1/repos/{repo}/branches"));
    page.branches
        .into_iter()
        .map(|b| (b.name, b.default))
        .collect()
}

fn named(list: &[(&str, bool)]) -> Vec<(String, bool)> {
    list.iter().map(|(n, d)| (n.to_string(), *d)).collect()
}

fn current(env: &Env, dir: &Path) -> String {
    env.ok(dir, "alice", &["branch", "--show-current"])
        .trim()
        .to_string()
}

const WORK: &str = "acv-12-testing-pyn";

#[test]
fn without_a_terminal_or_a_flag_no_default_branch_is_chosen() {
    let env = start_empty();
    let dir = plain(&env, "unchosen");
    git(&dir, &["checkout", "-q", "-b", WORK]);
    refused_with(&env, &dir, &[], "--default-branch");
    refused_with(
        &env,
        &dir,
        &["--default-branch", "trunk"],
        "there is no branch 'trunk'",
    );
    refused_with(
        &env,
        &dir,
        &["--default-branch", "main", "--default-from", WORK],
        "'main' is already a branch",
    );
    refused_with(
        &env,
        &dir,
        &["--default-branch", "trunk", "--default-from", "gone"],
        "no local branch 'gone'",
    );
}

#[test]
fn a_work_branch_is_renamed_into_the_default() {
    let env = start_empty();
    let dir = env.dir("renamed");
    git(&dir, &["init", "-q", "-b", WORK]);
    commit(&dir, "a.txt", b"a\n", "first");
    let tip = git(&dir, &["rev-parse", "HEAD"]);
    ok(&convert(
        &env,
        &dir,
        &["--default-branch", "main", "--default-from", WORK],
    ));
    assert_eq!(listed(&env, NEW), named(&[("main", true)]));
    assert_eq!(current(&env, &dir), "main");
    assert_eq!(git(&dir, &["rev-parse", WORK]), tip);
}

#[test]
fn a_default_only_on_the_remote_is_moved_with_the_local_branches() {
    let env = start_empty();
    let source = env.dir("source");
    git(
        &source,
        &["init", "-q", "-b", "develop", "--object-format=sha256"],
    );
    commit(&source, "a.txt", b"a\n", "first");
    let dir = env.dir("cloned");
    git(&dir, &["clone", "-q", source.to_str().unwrap(), "."]);
    git(&dir, &["checkout", "-q", "-b", WORK]);
    commit(&dir, "b.txt", b"b\n", "work");
    git(&dir, &["branch", "-q", "-D", "develop"]);

    ok(&convert(&env, &dir, &["--default-branch", "develop"]));
    assert_eq!(
        listed(&env, NEW),
        named(&[("develop", true), (WORK, false)])
    );
    // the starter policy sits on the default, so the work branch keeps its own tip
    assert_eq!(
        server_heads(&env, NEW)[WORK],
        git(&dir, &["rev-parse", WORK]).trim()
    );
    assert_eq!(current(&env, &dir), WORK);
}

#[test]
fn an_existing_empty_repository_takes_the_chosen_default() {
    let env = start_empty();
    env.ok(
        &env.dir("home"),
        "alice",
        &["repo", "create", NEW, "--no-policy"],
    );
    let dir = plain(&env, "existing");
    git(&dir, &["checkout", "-q", "-b", "develop"]);
    commit(&dir, "b.txt", b"b\n", "develop work");
    ok(&convert(&env, &dir, &["--default-branch", "develop"]));
    assert_eq!(
        listed(&env, NEW),
        named(&[("develop", true), ("main", false)])
    );
}

#[test]
fn the_default_branchs_policy_stands_when_the_checked_out_branch_has_none() {
    let env = start_empty();
    let dir = plain(&env, "main-policy");
    git(&dir, &["branch", "-q", WORK]);
    let own = "[meta]\ndefault = \"shared\"\n\n[exclusive]\npaths = [\"b.txt\"]\n";
    commit(&dir, ".pyn/pyn.toml", own.as_bytes(), "the team's policy");
    git(&dir, &["checkout", "-q", WORK]);
    ok(&convert(&env, &dir, &MAIN));
    assert_eq!(get_file(&env, ".pyn/pyn.toml"), own);
    assert_eq!(current(&env, &dir), WORK);
}

/// A commit on top of HEAD carrying `block` as its signature under `header`; nothing checks it here.
fn signed_commit(dir: &Path, file: &str, header: &str, block: &str) {
    let signature = format!("{header} -----BEGIN {block}-----\n c2ln\n -----END {block}-----\n");
    write(dir, file, b"x\n");
    git(dir, &["add", file]);
    let tree = git(dir, &["write-tree"]).trim().to_string();
    let parent = git(dir, &["rev-parse", "HEAD"]).trim().to_string();
    let body = format!(
        "tree {tree}\nparent {parent}\nauthor Ann <ann@example.com> 1700000000 +0000\ncommitter Cy <cy@example.com> 1700000000 +0000\n{signature}\n{file}\n"
    );
    commit_raw(dir, &body);
}

fn nothing_sent(env: &Env, err: &str) {
    assert_eq!(
        get_status(env, &format!("/v1/repos/{NEW}/branches")),
        404,
        "{err}"
    );
}

fn get_status(env: &Env, route: &str) -> u16 {
    reqwest::blocking::Client::new()
        .get(format!("{}{route}", env.url))
        .header("x-pyn-user", "alice")
        .send()
        .unwrap()
        .status()
        .as_u16()
}

#[test]
fn a_branch_name_git_cannot_list_is_named_and_refused_before_anything_is_sent() {
    use std::os::unix::ffi::OsStrExt;
    let env = start_empty();
    for (what, name) in [
        ("not UTF-8", &b"bad-\xff"[..]),
        ("a control character", &b"bad\x01name"[..]),
    ] {
        let dir = plain(&env, &format!("name-{}", what.len()));
        let heads = dir.join(".git/refs/heads");
        let main = std::fs::read(heads.join("main")).unwrap();
        std::fs::write(heads.join(std::ffi::OsStr::from_bytes(name)), main).unwrap();
        let out = convert(&env, &dir, &MAIN);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(128), "{what}: {err}");
        assert!(
            err.contains("bad-") || err.contains("bad\u{1}name") || err.contains("bad\x01name"),
            "{what}: {err}"
        );
        assert!(err.contains("Nothing was changed"), "{what}: {err}");
        nothing_sent(&env, &err);
    }
}

#[test]
fn a_commit_time_out_of_range_is_refused_before_anything_is_sent() {
    let env = start_empty();
    let dir = plain(&env, "far");
    write(&dir, "b.txt", b"b\n");
    git(&dir, &["add", "b.txt"]);
    let tree = git(&dir, &["write-tree"]).trim().to_string();
    let parent = git(&dir, &["rev-parse", "HEAD"]).trim().to_string();
    let body = format!(
        "tree {tree}\nparent {parent}\nauthor Ann <ann@example.com> 99999999999999999 +0000\ncommitter Ann <ann@example.com> 1700000000 +0000\n\nfar\n"
    );
    commit_raw(&dir, &body);
    let out = convert(&env, &dir, &MAIN);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(128), "{err}");
    assert!(err.contains("time is out of range"), "{err}");
    assert!(err.contains("nothing was changed"), "{err}");
    nothing_sent(&env, &err);
}

/// The confirmation `convert` prints before it stops for want of a terminal.
fn confirmation(env: &Env, dir: &Path) -> String {
    let args = [&["--repo", NEW, "convert", "--home", "pyn"][..], &MAIN].concat();
    let out = env.run(dir, "alice", &args);
    assert_eq!(out.status.code(), Some(128));
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn signed_commits_that_will_not_verify_are_counted_before_the_confirmation() {
    let env = start_empty();
    let unsigned = plain(&env, "unsigned");
    assert!(!confirmation(&env, &unsigned).contains("unverified"));

    let sha1 = plain(&env, "signed-sha1");
    signed_commit(&sha1, "b.txt", "gpgsig", "PGP SIGNATURE");
    signed_commit(&sha1, "c.txt", "gpgsig", "SSH SIGNATURE");
    let text = confirmation(&env, &sha1);
    assert!(
        text.contains("2 signed commits will show as unverified"),
        "{text}"
    );
    assert!(text.contains("issues/1983"), "{text}");
    assert!(!text.contains("when you no longer need it"), "{text}");

    // in a SHA-256 repository only an SSH signature stays one the server can check
    let sha256 = env.dir("signed-sha256");
    git(
        &sha256,
        &["init", "-q", "-b", "main", "--object-format=sha256"],
    );
    commit(&sha256, "a.txt", b"a\n", "first");
    signed_commit(&sha256, "b.txt", "gpgsig-sha256", "SSH SIGNATURE");
    assert!(!confirmation(&env, &sha256).contains("unverified"));
    signed_commit(&sha256, "c.txt", "gpgsig-sha256", "PGP SIGNATURE");
    let text = confirmation(&env, &sha256);
    assert!(
        text.contains("1 signed commit will show as unverified"),
        "{text}"
    );

    let out = ok(&convert(&env, &sha256, &MAIN));
    assert!(out.contains("keep it"), "{out}");
}

pub(crate) fn refused_with(env: &Env, dir: &Path, flags: &[&str], needle: &str) {
    let before = snapshot(dir);
    let out = convert(env, dir, flags);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(128), "{err}");
    assert!(err.contains(needle), "{err}");
    assert_eq!(snapshot(dir), before);
    let probe = reqwest::blocking::Client::new()
        .get(format!("{}/v1/repos/{NEW}/branches", env.url))
        .header("x-pyn-user", "alice")
        .send()
        .unwrap();
    assert_eq!(probe.status().as_u16(), 404, "the repository was created");
}

pub(crate) const POLICY: &str = ".pyn/pyn.toml";
const SHARED_V1: &[u8] = b"[meta]\ndefault = \"shared\"\n";
const SHARED_V2: &[u8] = b"[meta]\ndefault = \"shared\"\n# 2\n";

pub(crate) fn short(dir: &Path, rev: &str) -> String {
    // the message names the commit by its id here, in `.git`
    git(dir, &["rev-parse", rev])[..12].to_string()
}

/// Refused with each needle in the message, nothing created on the server and the folder untouched.
pub(crate) fn refused_policy(env: &Env, dir: &Path, needles: &[&str]) {
    let before = snapshot(dir);
    let out = convert(env, dir, &MAIN);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(128), "{err}");
    for needle in needles.iter().chain(&[POLICY, "nothing was changed"]) {
        assert!(err.contains(needle), "{needle}: {err}");
    }
    assert!(!err.contains("This moves"), "{err}");
    assert_eq!(snapshot(dir), before);
    let probe = reqwest::blocking::Client::new()
        .get(format!("{}/v1/repos/{NEW}/branches", env.url))
        .header("x-pyn-user", "alice")
        .send()
        .unwrap();
    assert_eq!(probe.status().as_u16(), 404, "the repository was created");
}

#[test]
fn a_branch_that_changes_the_policy_is_refused_before_anything_is_sent() {
    let env = start_empty();

    let changes = plain(&env, "changes");
    commit(&changes, POLICY, SHARED_V1, "add");
    git(&changes, &["checkout", "-q", "-b", "tune"]);
    commit(&changes, POLICY, SHARED_V2, "change");
    git(&changes, &["checkout", "-q", "-b", "drop", "main"]);
    git(&changes, &["rm", "-q", POLICY]);
    git(&changes, &["commit", "-q", "-m", "remove"]);
    refused_policy(
        &env,
        &changes,
        &[
            &format!(
                "branch 'tune': commit {} changes {POLICY}",
                short(&changes, "tune")
            ),
            &format!(
                "branch 'drop': commit {} deletes {POLICY}",
                short(&changes, "drop")
            ),
        ],
    );

    // what the message says to do
    git(&changes, &["checkout", "-q", "main"]);
    for name in ["tune", "drop"] {
        env.ok(
            &changes,
            "alice",
            &["tag", "--no-sign", &format!("keep/{name}"), name],
        );
        env.ok(&changes, "alice", &["branch", "-D", name]);
    }
    ok(&convert(&env, &changes, &MAIN));
    assert_eq!(listed(&env, NEW), named(&[("main", true)]));
}

#[test]
fn a_default_history_that_cannot_carry_the_policy_is_refused_before_anything_is_sent() {
    let env = start_empty();

    let gone = plain(&env, "gone");
    commit(&gone, POLICY, SHARED_V1, "add");
    git(&gone, &["rm", "-q", POLICY]);
    git(&gone, &["commit", "-q", "-m", "remove"]);
    let line = format!(
        "default branch 'main': commit {} deletes {POLICY}",
        short(&gone, "main")
    );
    refused_policy(&env, &gone, &[&line, "rewrite it"]);

    let broken = plain(&env, "broken");
    commit(&broken, POLICY, b"[meta]\nlocks = 3\n", "add");
    let line = format!(
        "default branch 'main': commit {} has a {POLICY} the server does not take: unknown field `locks`",
        short(&broken, "main")
    );
    refused_policy(&env, &broken, &[&line, "rewrite it"]);
}

#[test]
fn a_policy_changed_in_the_push_that_adds_it_is_moved() {
    let env = start_empty();
    let dir = plain(&env, "twice");
    commit(&dir, "art/x", b"1", "art");
    commit(&dir, POLICY, SHARED_V1, "add");
    commit(&dir, POLICY, ART_LOCKED, "lock art");
    commit(&dir, "src.txt", b"s", "shared");
    ok(&convert(&env, &dir, &MAIN));
    assert_eq!(get_file(&env, POLICY).as_bytes(), ART_LOCKED);
}

#[test]
fn a_branch_that_adds_a_policy_of_its_own_is_moved() {
    let env = start_empty();
    let dir = plain(&env, "adds");
    git(&dir, &["checkout", "-q", "-b", "tune"]);
    commit(&dir, POLICY, SHARED_V1, "add");
    git(&dir, &["checkout", "-q", "main"]);
    ok(&convert(&env, &dir, &MAIN));
    assert_eq!(server_heads(&env, NEW).len(), 2);
    assert_eq!(
        get_file(&env, POLICY),
        pyn_core::rules::DEFAULT_INITIAL_POLICY
    );
}

#[test]
fn a_branch_forked_after_the_policy_was_added_and_merged_back_is_moved() {
    let env = start_empty();
    let dir = plain(&env, "forked");
    commit(&dir, POLICY, SHARED_V1, "add");
    git(&dir, &["checkout", "-q", "-b", "side"]);
    commit(&dir, "s.txt", b"s\n", "side");
    git(&dir, &["checkout", "-q", "main"]);
    commit(&dir, "m.txt", b"m\n", "on main");
    // the side branch takes main in, then main takes the side branch back
    git(&dir, &["checkout", "-q", "side"]);
    git(&dir, &["merge", "-q", "--no-ff", "-m", "update", "main"]);
    git(&dir, &["checkout", "-q", "main"]);
    git(&dir, &["merge", "-q", "--no-ff", "-m", "merge", "side"]);
    git(&dir, &["branch", "-q", "-d", "side"]);
    ok(&convert(&env, &dir, &MAIN));
    assert_eq!(listed(&env, NEW), named(&[("main", true)]));
    assert_eq!(get_file(&env, POLICY).as_bytes(), SHARED_V1);
    assert_eq!(get_file(&env, "s.txt"), "s\n");
}

#[test]
fn a_branch_that_only_merges_the_policy_in_is_moved() {
    let env = start_empty();
    let dir = plain(&env, "merged-in");
    git(&dir, &["checkout", "-q", "-b", "feature"]);
    commit(&dir, "f.txt", b"f\n", "feature");
    git(&dir, &["checkout", "-q", "main"]);
    commit(&dir, POLICY, SHARED_V1, "add");
    git(&dir, &["checkout", "-q", "feature"]);
    git(&dir, &["merge", "-q", "--no-ff", "-m", "update", "main"]);
    ok(&convert(&env, &dir, &MAIN));
    assert_eq!(server_heads(&env, NEW).len(), 2);
}

#[test]
fn a_policy_that_lists_itself_shared_is_refused_before_anything_is_sent() {
    let env = start_empty();
    let shared = format!("[meta]\ndefault = \"shared\"\n[shared]\npaths = [\"{POLICY}\"]\n");
    let dir = plain(&env, "self-shared");
    commit(&dir, POLICY, shared.as_bytes(), "add");
    refused_policy(&env, &dir, &["cannot be shared"]);
}

pub(crate) const ART_LOCKED: &[u8] =
    b"[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"art/\"]\n";

/// A repository with `art/x` on `main`, then the commits of `before`, then the policy that makes `art/` exclusive.
pub(crate) fn locked_art(env: &Env, name: &str, before: impl Fn(&Path)) -> PathBuf {
    let dir = plain(env, name);
    commit(&dir, "art/x", b"1", "art");
    before(&dir);
    commit(&dir, POLICY, ART_LOCKED, "lock art");
    dir
}

pub(crate) fn side_branch(dir: &Path, name: &str, path: &str, bytes: &[u8]) {
    git(dir, &["checkout", "-q", "-b", name]);
    commit(dir, path, bytes, name);
    git(dir, &["checkout", "-q", "main"]);
}

pub(crate) fn merge_and_drop(dir: &Path, name: &str) {
    git(dir, &["merge", "-q", "--no-ff", "-m", "merge", name]);
    git(dir, &["branch", "-q", "-D", name]);
}

#[test]
fn a_default_commit_that_changes_a_locked_path_is_refused_before_anything_is_sent() {
    let env = start_empty();
    // the merge splits the push between the commit that adds the art and the one that changes it
    let dir = locked_art(&env, "changed", |d| {
        side_branch(d, "side", "f.txt", b"f");
        commit(d, "g.txt", b"g", "main moves");
        merge_and_drop(d, "side");
    });
    commit(&dir, "art/x", b"2", "after the policy");
    commit(&dir, "src.txt", b"s", "shared");
    let line = format!(
        "default branch 'main': commit {} changes art/x",
        short(&dir, "main~1")
    );
    refused_policy(&env, &dir, &[&line, "rewrite it"]);
}

#[test]
fn a_locked_path_changed_past_a_branch_from_before_the_policy_is_moved() {
    let env = start_empty();
    let dir = locked_art(&env, "past", |d| side_branch(d, "side", "f.txt", b"f"));
    commit(&dir, "art/x", b"2", "after the policy");
    ok(&convert(&env, &dir, &MAIN));
    assert_eq!(server_heads(&env, NEW).len(), 2);
    assert_eq!(get_file(&env, "art/x"), "2");
}

#[test]
fn a_locked_path_added_and_changed_in_one_push_is_moved() {
    let env = start_empty();
    let dir = locked_art(&env, "one-push", |_| {});
    commit(&dir, "art/x", b"2", "after the policy");
    ok(&convert(&env, &dir, &MAIN));
    assert_eq!(get_file(&env, "art/x"), "2");
}

#[test]
fn a_locked_path_the_history_only_adds_to_is_moved() {
    let env = start_empty();
    let dir = locked_art(&env, "added", |d| side_branch(d, "side", "f.txt", b"f"));
    commit(&dir, "art/y", b"2", "after the policy");
    // a file the merge itself adds
    git(&dir, &["merge", "-q", "--no-ff", "--no-commit", "side"]);
    write(&dir, "art/z", b"3");
    git(&dir, &["add", "art/z"]);
    git(&dir, &["commit", "-q", "-m", "merge"]);
    git(&dir, &["branch", "-q", "-D", "side"]);
    ok(&convert(&env, &dir, &MAIN));
    assert_eq!(get_file(&env, "art/y"), "2");
    assert_eq!(get_file(&env, "art/z"), "3");
}

#[test]
fn a_merge_that_brings_in_a_locked_path_change_is_refused_before_anything_is_sent() {
    let env = start_empty();

    // the branch changed the path before the policy existed
    let early = locked_art(&env, "early", |d| side_branch(d, "side", "art/x", b"2"));
    merge_and_drop(&early, "side");
    let line = format!(
        "default branch 'main': commit {} merges a change to art/x",
        short(&early, "main")
    );
    refused_policy(&env, &early, &[&line]);

    // both sides changed it and the merge kept the default branch's version
    let ours = locked_art(&env, "ours", |d| {
        side_branch(d, "side", "art/x", b"2");
        commit(d, "art/x", b"3", "art on main");
    });
    git(
        &ours,
        &["merge", "-q", "--no-ff", "-s", "ours", "-m", "keep", "side"],
    );
    git(&ours, &["branch", "-q", "-D", "side"]);
    let line = format!("commit {} merges a change to art/x", short(&ours, "main"));
    refused_policy(&env, &ours, &[&line]);

    // the merged branch forked after the policy
    let late = locked_art(&env, "late", |_| {});
    side_branch(&late, "side", "art/x", b"2");
    let line = format!("commit {} changes art/x", short(&late, "side"));
    merge_and_drop(&late, "side");
    refused_policy(&env, &late, &[&line]);
}

#[test]
fn a_branch_that_changes_a_locked_path_is_refused_until_it_is_left_out() {
    let env = start_empty();
    let dir = locked_art(&env, "branches", |d| {
        side_branch(d, "feature", "f.txt", b"f");
        commit(d, "art/x", b"2", "art on main");
    });
    side_branch(&dir, "paint", "art/x", b"3");
    git(&dir, &["checkout", "-q", "feature"]);
    git(&dir, &["merge", "-q", "--no-ff", "-m", "update", "main"]);
    git(&dir, &["checkout", "-q", "main"]);
    refused_policy(
        &env,
        &dir,
        &[
            &format!(
                "branch 'paint': commit {} changes art/x",
                short(&dir, "paint")
            ),
            &format!(
                "branch 'feature': commit {} merges a change to art/x",
                short(&dir, "feature")
            ),
            "pyn branch -D",
        ],
    );

    for name in ["paint", "feature"] {
        git(&dir, &["branch", "-q", "-D", name]);
    }
    ok(&convert(&env, &dir, &MAIN));
    assert_eq!(listed(&env, NEW), named(&[("main", true)]));
}

#[test]
fn locked_paths_the_move_needs_no_lock_for_are_moved() {
    let env = start_empty();
    // changed by the commit that adds the policy, and added on a branch from before it
    let dir = plain(&env, "free");
    commit(&dir, "art/x", b"1", "art");
    side_branch(&dir, "old", "art/new", b"n");
    side_branch(&dir, "kept", "art/kept", b"k");
    write(&dir, "art/x", b"2");
    write(&dir, POLICY, ART_LOCKED);
    git(&dir, &["add", "art/x", POLICY]);
    git(&dir, &["commit", "-q", "-m", "lock art"]);
    merge_and_drop(&dir, "old");
    commit(&dir, "src.txt", b"s", "shared");
    ok(&convert(&env, &dir, &MAIN));
    assert_eq!(server_heads(&env, NEW).len(), 2);
    assert_eq!(get_file(&env, "art/x"), "2");
    assert_eq!(get_file(&env, "art/new"), "n");
}

/// The server commits the mode change on top of a push, so a later push of the default branch would not build on it.
#[test]
fn a_default_branch_pushed_on_past_a_mode_change_is_refused_before_anything_is_sent() {
    let env = start_empty();
    // more merges than one push holds follow the policy
    let dir = locked_art(&env, "parts", |_| {});
    let at = short(&dir, "main");
    for n in 0..51 {
        side_branch(&dir, "side", "src.txt", format!("{n}").as_bytes());
        merge_and_drop(&dir, "side");
    }
    refused_policy(&env, &dir, &[&at, "art/x"]);

    // what the message says to do
    git(&dir, &["rm", "-q", "--cached", POLICY]);
    git(&dir, &["commit", "-q", "-m", "untrack"]);
    git(&dir, &["checkout", "-q", "--orphan", "new"]);
    git(&dir, &["commit", "-q", "-m", "without the policy"]);
    git(&dir, &["branch", "-q", "-M", "main"]);
    ok(&convert(&env, &dir, &MAIN));
    assert_eq!(get_file(&env, "art/x"), "1");
    assert_eq!(get_file(&env, POLICY).as_bytes(), ART_LOCKED);
}

#[test]
fn a_branch_merged_after_a_mode_change_goes_in_the_same_push() {
    let env = start_empty();
    let dir = locked_art(&env, "same", |_| {});
    side_branch(&dir, "side", "src.txt", b"s");
    merge_and_drop(&dir, "side");
    ok(&convert(&env, &dir, &MAIN));
    assert_eq!(listed(&env, NEW), named(&[("main", true)]));
    assert_eq!(get_file(&env, "src.txt"), "s");
}

#[test]
fn a_long_default_history_with_an_early_mode_change_is_refused_before_anything_is_sent() {
    let env = start_empty();
    let dir = locked_art(&env, "long-locked", |_| {});
    let at = short(&dir, "main");
    let tip = git(&dir, &["rev-parse", "main"]);
    let mut stream = String::new();
    for n in 1..=2100 {
        let body = format!("{n}\n");
        let from = if n == 1 {
            format!("from {}\n", tip.trim())
        } else {
            String::new()
        };
        stream.push_str(&format!(
            "commit refs/heads/main\ncommitter C <c@x> {n} +0000\ndata 2\nc\n{from}M 100644 inline f.txt\ndata {}\n{body}\n",
            body.len()
        ));
    }
    fast_import(&dir, &stream);
    git(&dir, &["checkout", "-q", "-f", "main"]);
    refused_policy(&env, &dir, &[&at, "art/x"]);
}

#[test]
fn a_default_branch_in_parts_moves_when_the_policy_locks_nothing_there_yet() {
    let env = start_empty();
    let dir = plain(&env, "nothing-locked");
    commit(&dir, POLICY, ART_LOCKED, "lock art");
    side_branch(&dir, "side", "src.txt", b"s");
    merge_and_drop(&dir, "side");
    ok(&convert(&env, &dir, &MAIN));
    assert_eq!(get_file(&env, "src.txt"), "s");
}

/// git with `home` holding its global excludes file; standard output.
fn git_at(home: &Path, dir: &Path, args: &[&str]) -> String {
    let out = Command::new(crate::gitsrv::program("git"))
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("XDG_CONFIG_HOME", home)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn git_untracked(home: &Path, dir: &Path) -> BTreeSet<String> {
    git_at(
        home,
        dir,
        &["ls-files", "--others", "--exclude-standard", "-z"],
    )
    .split('\0')
    .filter(|p| !p.is_empty())
    .map(str::to_string)
    .collect()
}

fn pyn_untracked(env: &Env, dir: &Path) -> BTreeSet<String> {
    env.ok(dir, "alice", &["status", "--porcelain"])
        .lines()
        .filter_map(|l| l.strip_prefix("?? "))
        .map(|p| p.trim_matches('"').to_string())
        .collect()
}

const IGNORED_CASES: [&str; 34] = [
    "keep.log",
    "a.log",
    "src/deep/b.log",
    "target/debug/app",
    "web/node_modules/x/y.js",
    "web/dist/app.js",
    "web/keep/dist/app.js",
    "web/local.env",
    "web/src/local.env",
    "web/src/keep.log",
    "web/src/trace.log",
    "web/anchored.txt",
    "web/src/anchored.txt",
    "native/a.c",
    "native/a.o",
    "native/sub/b.c",
    "native/sub/b.o",
    "native/sub/notes.txt",
    "odd [1]/x.tmp",
    "odd [1]/y.txt",
    "odd 1/x.tmp",
    "docs/a/private/n.md",
    "docs/private.md",
    ".env",
    ".venv/lib/site.py",
    "mine.txt",
    "src/scratch/s.txt",
    "everywhere.swp",
    "src/everywhere.swp",
    "build",
    "src/build/out.bin",
    "src/new.txt",
    "top.txt",
    "src/top.txt",
];

/// A repository whose ignore rules sit in nested `.gitignore` files, `info/exclude` and the global excludes file.
fn ignoring_repository(env: &Env) -> (PathBuf, PathBuf) {
    let home = env.dir("home");
    write(&home, "git/ignore", b"*.swp\n");
    let dir = plain(env, "ignoring");
    commit(
        &dir,
        ".gitignore",
        b"*.log\n!keep.log\ntarget/\n/top.txt\n.env\nbuild/\ndocs/**/private/\n",
        "root rules",
    );
    commit(
        &dir,
        "web/.gitignore",
        b"node_modules/\ndist\n!keep/dist\nlocal.env\n/anchored.txt\n",
        "web rules",
    );
    commit(&dir, "web/src/.gitignore", b"!*.log\ntrace.log\n", "deeper");
    // tracked although it ignores itself, so its rules are still the repository's
    write(&dir, "native/.gitignore", b"*\n!*/\n!*.c\n");
    git(&dir, &["add", "-f", "native/.gitignore"]);
    git(&dir, &["commit", "-q", "-m", "allow list"]);
    commit(&dir, "odd [1]/.gitignore", b"*.tmp\n", "odd folder");
    write(&dir, "target/kept.txt", b"tracked\n");
    git(&dir, &["add", "-f", "target/kept.txt"]);
    git(
        &dir,
        &["commit", "-q", "-m", "tracked in an ignored folder"],
    );
    write(
        &dir,
        ".git/info/exclude",
        b"# personal\n.pyn/\nmine.txt\nscratch/\n",
    );
    write(&dir, ".venv/.gitignore", b"*\n");
    for path in IGNORED_CASES {
        write(&dir, path, b"x\n");
    }
    (home, dir)
}

#[test]
fn the_folder_ignores_after_conversion_what_git_ignored_before() {
    let env = start_empty();
    let (home, dir) = ignoring_repository(&env);
    let untracked = git_untracked(&home, &dir);
    assert!(untracked.len() > 5 && untracked.len() < IGNORED_CASES.len() - 10);
    // a checkout of the same commit with only the repository's own rules
    let teammate = env.dir("teammate");
    git(&teammate, &["clone", "-q", dir.to_str().unwrap(), "."]);
    let nothing = env.dir("no-home");
    for path in IGNORED_CASES {
        write(&teammate, path, b"x\n");
    }
    let shared_only = git_untracked(&nothing, &teammate);
    assert_ne!(shared_only, untracked);
    write(&dir, "target/kept.txt", b"changed\n");
    let named = [
        "web/node_modules",
        "src/deep/b.log",
        "target",
        "src/new.txt",
        "src",
    ];
    let accepted_by_git = named.map(|path| {
        Command::new(crate::gitsrv::program("git"))
            .arg("-C")
            .arg(&dir)
            .args(["add", "--dry-run", path])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("XDG_CONFIG_HOME", &home)
            .output()
            .unwrap()
            .status
            .success()
    });
    git(&dir, &["checkout", "-q", "target/kept.txt"]);

    let mut args = vec!["--repo", NEW, "convert", "--home", "pyn", "--yes"];
    args.extend(MAIN);
    let xdg = [("XDG_CONFIG_HOME", home.to_str().unwrap())];
    ok(&env.run_with_vars(&dir, "alice", &args, "UTC", &xdg));

    assert_eq!(pyn_untracked(&env, &dir), untracked);
    let status = env.ok(&dir, "alice", &["status", "--porcelain"]);
    assert!(status.lines().all(|l| l.starts_with("?? ")), "{status}");
    let shared = std::fs::read_to_string(dir.join(".pyn/ignore")).unwrap();
    assert_eq!(get_file(&env, ".pyn/ignore"), shared);
    assert!(!shared.contains("mine.txt") && !shared.contains(".venv"));

    let clones = env.dir("clones");
    let clone = clones.join("one");
    env.ok(&clones, "alice", &["clone", NEW, clone.to_str().unwrap()]);
    for path in IGNORED_CASES {
        write(&clone, path, b"x\n");
    }
    let mut seen = pyn_untracked(&env, &clone);
    // the clone has no file for a path the original never committed
    seen.retain(|p| shared_only.contains(p));
    assert_eq!(seen, shared_only);
    assert!(
        pyn_untracked(&env, &clone)
            .iter()
            .all(|p| shared_only.contains(p))
    );

    write(&dir, "target/kept.txt", b"changed\n");
    let accepted = named.map(|path| {
        env.run(&dir, "alice", &["add", "--dry-run", path])
            .status
            .success()
    });
    assert_eq!(accepted, accepted_by_git, "{named:?}");
    write(&dir, "target/kept.txt", b"tracked\n");

    env.ok(&dir, "alice", &["commit", "-u", "-m", "everything new"]);
    assert!(pyn_untracked(&env, &dir).is_empty());
    let files = env.ok(&dir, "alice", &["files"]);
    assert!(
        !files.contains(".env") && !files.contains("node_modules"),
        "{files}"
    );
}

#[test]
fn an_existing_ignore_file_is_sent_as_it_is() {
    let env = start_empty();
    let dir = plain(&env, "own-ignore");
    commit(&dir, ".gitignore", b"*.log\n", "rules");
    write(&dir, ".pyn/ignore", b"*.tmp\n");
    ok(&convert(&env, &dir, &MAIN));
    assert_eq!(get_file(&env, ".pyn/ignore"), "*.tmp\n");
    assert_eq!(std::fs::read(dir.join(".pyn/ignore")).unwrap(), b"*.tmp\n");
}

#[test]
fn an_ignore_file_the_history_tracks_is_not_replaced() {
    let env = start_empty();
    let dir = plain(&env, "tracked-ignore");
    commit(&dir, ".gitignore", b"*.log\n", "rules");
    commit(&dir, ".pyn/ignore", b"*.tmp\n", "own rules");
    let ids = lines(&git(&dir, &["log", "--format=%H"])).len();
    ok(&convert(&env, &dir, &MAIN));
    assert_eq!(get_file(&env, ".pyn/ignore"), "*.tmp\n");
    assert_eq!(std::fs::read(dir.join(".pyn/ignore")).unwrap(), b"*.tmp\n");
    // only the policy is added to the history
    assert_eq!(held_len(&env), ids + 1);
}

#[test]
fn the_ignore_file_is_committed_before_a_policy_that_locks_it() {
    let env = start_empty();
    let dir = plain(&env, "locked-ignore");
    commit(&dir, ".gitignore", b"*.log\n", "rules");
    write(&dir, ".pyn/pyn.toml", b"[meta]\ndefault = \"exclusive\"\n");
    ok(&convert(&env, &dir, &MAIN));
    assert!(get_file(&env, ".pyn/ignore").contains("*.log"));
    assert!(
        dir.join(".pyn/ignore")
            .metadata()
            .unwrap()
            .permissions()
            .readonly()
    );
}

#[test]
fn a_new_ignore_file_needs_no_lock_after_the_historys_own_policy() {
    let env = start_empty();
    let dir = plain(&env, "needs-no-lock");
    commit(&dir, ".gitignore", b"*.log\n", "rules");
    commit(
        &dir,
        ".pyn/pyn.toml",
        b"[meta]\ndefault = \"exclusive\"\n",
        "own policy",
    );
    ok(&convert(&env, &dir, &MAIN));
    assert!(get_file(&env, ".pyn/ignore").contains("*.log"));
}

#[cfg(unix)]
fn link(target: &Path, at: &Path) {
    std::fs::create_dir_all(at.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(target, at).unwrap();
}

#[cfg(unix)]
#[test]
fn conversion_only_uses_regular_files_under_the_pyn_folder() {
    let env = start_empty();
    let outside = env.dir("outside");
    write(&outside, "held", b"outside\n");
    let before = snapshot(&outside);
    let cases = [
        (".pyn/ignore", "held"),
        (".pyn/ignore", "missing"),
        (".pyn/pyn.toml", "held"),
        (".pyn/pyn.toml", "missing"),
        (".pyn/local_only/ignore", "held"),
        (".pyn/local_only/ignore", "missing"),
        (".pyn/local_only/config.toml", "missing"),
        (".pyn/local_only/cache/upload", "held"),
        (".pyn/local_only", ""),
        (".pyn", ""),
    ];
    for (n, (path, target)) in cases.into_iter().enumerate() {
        let dir = plain(&env, &format!("case-{n}"));
        commit(&dir, ".gitignore", b"*.log\n", "rules");
        link(&outside.join(target), &dir.join(path));
        refused(&env, &dir, 128, "Nothing was changed");
        assert_eq!(snapshot(&outside), before, "{path} -> {target}");
    }

    let tracked = plain(&env, "tracked-link");
    link(&outside.join("held"), &tracked.join(".pyn/ignore"));
    git(&tracked, &["add", ".pyn/ignore"]);
    git(&tracked, &["commit", "-q", "-m", "a link"]);
    refused(&env, &tracked, 128, "Nothing was changed");

    let folder = plain(&env, "folder-for-a-file");
    std::fs::create_dir_all(folder.join(".pyn/ignore")).unwrap();
    refused(&env, &folder, 128, "Nothing was changed");
    assert_eq!(snapshot(&outside), before);
}

#[cfg(unix)]
#[test]
fn files_and_links_of_the_pyn_folder_move_with_the_history() {
    let env = start_empty();
    let dir = plain(&env, "shared");
    commit(&dir, ".pyn/CODEOWNERS", b"* @alice\n", "owners");
    link(Path::new("CODEOWNERS"), &dir.join(".pyn/owners"));
    git(&dir, &["add", ".pyn/owners"]);
    git(&dir, &["commit", "-q", "-m", "a link"]);
    ok(&convert(&env, &dir, &MAIN));
    assert_eq!(get_file(&env, ".pyn/CODEOWNERS"), "* @alice\n");
    assert_eq!(get_file(&env, ".pyn/owners"), "CODEOWNERS");
}

#[cfg(unix)]
#[test]
fn files_reached_through_a_link_are_left_alone() {
    let env = start_empty();
    let outside = env.dir("elsewhere");
    write(&outside, "art.png", b"pixels\n");
    let dir = plain(&env, "linked-folder");
    commit(&dir, "art/art.png", b"pixels\n", "art");
    link(&outside.join("art.png"), &dir.join("shortcut.png"));
    git(&dir, &["add", "shortcut.png"]);
    git(&dir, &["commit", "-q", "-m", "a link"]);
    std::fs::remove_dir_all(dir.join("art")).unwrap();
    link(&outside, &dir.join("art"));
    ok(&convert(&env, &dir, &MAIN));
    let meta = outside.join("art.png").metadata().unwrap();
    assert!(!meta.permissions().readonly());
}

/// A server whose initial policy locks `png` files, with `NEW` created empty.
pub(crate) fn empty_locking_repository() -> Env {
    let env = common::start_default_server();
    env.ok(
        &env.dir("home"),
        "alice",
        &["repo", "create", NEW, "--no-policy"],
    );
    env
}

/// Refused with the folder untouched and nothing on the server.
pub(crate) fn refused_by_the_repository(env: &Env, dir: &Path, needles: &[&str]) {
    let before = snapshot(dir);
    let out = convert(env, dir, &MAIN);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(128), "{err}");
    for needle in needles.iter().chain(&["nothing was changed"]) {
        assert!(err.contains(needle), "{needle}: {err}");
    }
    assert_eq!(snapshot(dir), before);
    assert!(server_heads(env, NEW).is_empty(), "{err}");
}

#[test]
fn a_history_the_existing_repository_would_stop_partway_is_refused_before_anything_is_sent() {
    let env = empty_locking_repository();
    let dir = env.dir("branch");
    git(&dir, &["init", "-q", "-b", "main"]);
    commit(&dir, "hero.png", b"\x89PNG1", "art");
    side_branch(&dir, "side", "hero.png", b"\x89PNG2");
    commit(&dir, "hero.png", b"\x89PNG3", "art on main");
    let line = format!(
        "branch 'side': commit {} changes hero.png",
        short(&dir, "side")
    );
    refused_by_the_repository(&env, &dir, &[&line]);
}

#[test]
fn a_merge_that_rewrites_a_file_only_the_merged_side_has_is_refused_before_anything_is_sent() {
    let env = start_empty();
    let dir = locked_art(&env, "rewritten", |d| side_branch(d, "side", "f.txt", b"f"));
    git(&dir, &["checkout", "-q", "side"]);
    commit(&dir, "art/n", b"side", "art on side");
    git(&dir, &["checkout", "-q", "main"]);
    git(&dir, &["merge", "-q", "--no-ff", "--no-commit", "side"]);
    write(&dir, "art/n", b"other");
    git(&dir, &["add", "art/n"]);
    git(&dir, &["commit", "-q", "-m", "merge"]);
    git(&dir, &["branch", "-q", "-D", "side"]);
    let line = format!("commit {} merges a change to art/n", short(&dir, "main"));
    refused_policy(&env, &dir, &[&line]);
}

#[test]
fn a_file_added_and_changed_in_one_push_is_moved_into_a_locking_repository() {
    let env = empty_locking_repository();
    let dir = env.dir("same-push");
    git(&dir, &["init", "-q", "-b", "main"]);
    commit(&dir, "hero.png", b"\x89PNG1", "art");
    commit(&dir, "hero.png", b"\x89PNG2", "art again");
    commit(&dir, "src.txt", b"s", "shared");
    ok(&convert(&env, &dir, &MAIN));
    assert_eq!(server_heads(&env, NEW).len(), 1);
    assert!(get_file(&env, "hero.png").ends_with("PNG2"));
}
