//! The LFS client's tus upload against the repository's own server, including a transfer that breaks off midway,
//! and `pyn push` from a git repository through a front that limits request bodies.

use crate::common;
use crate::gitsrv::{init, run};
use crate::upload_parts::{MIB, largest, noise};

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use pyn_git::Config;
use pyn_gittransport::credential::Prompt;
use pyn_gittransport::lfs::{Client, Object};
use pyn_gittransport::{Env, Error};
use pyn_testkit::front::Seen;
use reqwest::Url;
use sha2::{Digest, Sha256};
use tempfile::tempdir;

struct NoPrompt;

impl Prompt for NoPrompt {
    fn ask(&mut self, _prompt: &str, _secret: bool) -> pyn_gittransport::Result<String> {
        Err(Error::Credential("no prompt".into()))
    }
}

fn client(env: &common::Env, home: &Path) -> Client {
    let url = format!("{}/v1/repos/alice/game/info/lfs", env.url);
    let config = Config::parse(b"[http]\n\textraheader = X-Pyn-User: alice\n").unwrap();
    let vars = Env::default()
        .with("HOME", home.to_str().unwrap())
        .with("GIT_CONFIG_NOSYSTEM", "1")
        .with("GIT_TERMINAL_PROMPT", "0");
    Client::new(
        Url::parse(&url).unwrap(),
        &config,
        &vars,
        Box::new(NoPrompt),
    )
    .unwrap()
}

fn content(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 31 % 251) as u8).collect()
}

fn object(data: &[u8]) -> Object {
    Object {
        oid: hex::encode(Sha256::digest(data)),
        size: data.len() as u64,
    }
}

fn fetch(c: &mut Client, o: &Object, dir: &Path) -> Vec<u8> {
    let tmp = dir.join("dl");
    let got = dir.join("got");
    c.download(std::slice::from_ref(o), &tmp, &mut |_, p| {
        fs::copy(p, &got)?;
        Ok(())
    })
    .unwrap();
    fs::read(got).unwrap()
}

#[test]
fn an_object_uploads_through_tus_and_downloads_back() {
    let env = common::start();
    let dir = tempdir().unwrap();
    let data = content(3 << 20);
    let o = object(&data);
    fs::write(dir.path().join("src"), &data).unwrap();
    let mut c = client(&env, dir.path());
    let sent = c
        .upload(std::slice::from_ref(&o), &|_| {
            fs::File::open(dir.path().join("src"))
        })
        .unwrap();
    assert_eq!(sent, 1);
    assert_eq!(fetch(&mut c, &o, dir.path()), data);
    let sent = c
        .upload(std::slice::from_ref(&o), &|_| {
            unreachable!("the server has it")
        })
        .unwrap();
    assert_eq!(sent, 0);
}

#[test]
fn an_upload_cut_off_midway_resumes_where_the_server_stopped() {
    let env = common::start();
    let dir = tempdir().unwrap();
    let data = content(2 << 20);
    let o = object(&data);
    fs::write(dir.path().join("full"), &data).unwrap();
    fs::write(dir.path().join("short"), &data[..600_000]).unwrap();
    let opened = AtomicUsize::new(0);
    let mut c = client(&env, dir.path());
    let sent = c
        .upload(std::slice::from_ref(&o), &|_| {
            let n = opened.fetch_add(1, Ordering::SeqCst) + 1;
            // The first attempt promises the whole object but can only supply part of it.
            let name = if n == 1 { "short" } else { "full" };
            fs::File::open(dir.path().join(name))
        })
        .unwrap();
    assert_eq!(sent, 1);
    assert!(
        opened.load(Ordering::SeqCst) >= 2,
        "the upload was attempted again"
    );
    assert_eq!(fetch(&mut c, &o, dir.path()), data);
}

/// A git repository whose LFS server is the front's and whose remote is a plain bare repository, with `data` committed
/// as the LFS file `Source/big.bin`.
fn git_home(env: &common::Env, data: &[u8]) -> PathBuf {
    let dir = pyn_git::canonicalize(env.dir("git")).unwrap();
    let bare = env.dir("served.git");
    init(&dir, "sha1", false);
    init(&bare, "sha1", true);
    let lfs = format!("{}/v1/repos/alice/game/info/lfs", env.url);
    for (key, value) in [
        ("user.name", "t"),
        ("user.email", "t@example.com"),
        ("lfs.url", lfs.as_str()),
        ("http.extraHeader", "X-Pyn-User: alice"),
    ] {
        run(&dir, &["config", key, value]);
    }
    run(&dir, &["remote", "add", "origin", bare.to_str().unwrap()]);
    fs::write(
        dir.join(".gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    fs::create_dir(dir.join("Source")).unwrap();
    fs::write(dir.join("Source/big.bin"), data).unwrap();
    env.ok(&dir, "alice", &["add", ".gitattributes", "Source/big.bin"]);
    env.ok(&dir, "alice", &["commit", "-q", "-m", "one"]);
    dir
}

/// The upload requests that carried bytes; the push must have got as far as sending some.
fn patches<'a>(seen: &'a [Seen], stderr: &str) -> Vec<&'a Seen> {
    assert!(
        seen.iter()
            .any(|s| s.path.ends_with("/objects/batch") && s.status == 200),
        "the LFS server answered no batch: {seen:?}\n{stderr}"
    );
    let patches: Vec<&Seen> = seen.iter().filter(|s| s.method == "PATCH").collect();
    assert!(
        !patches.is_empty(),
        "no upload was started: {seen:?}\n{stderr}"
    );
    patches
}

#[test]
fn a_git_push_sends_an_object_of_many_parts_within_the_part_size() {
    let env = common::start();
    let data = noise(5 * 4 * MIB + 12_345, 1);
    let dir = git_home(&env, &data);
    env.ok(
        &dir,
        "alice",
        &["config", "set", "upload_part_size", "4MiB"],
    );
    env.front.cap(Some(4 * MIB));

    let out = env.run(&dir, "alice", &["push", "origin", "main"]);
    let err = String::from_utf8_lossy(&out.stderr);
    let seen = env.front.take();
    let patches = patches(&seen, &err);
    assert!(
        largest(&seen) <= 4 * MIB,
        "a request was over the part size: {seen:?}"
    );
    assert!(patches.iter().all(|s| s.status == 204), "{patches:?}");
    assert!(out.status.success(), "{err}");
    assert_eq!(
        patches.iter().map(|s| s.size).sum::<usize>(),
        data.len(),
        "every byte is sent once"
    );
    let home = env.dir("home");
    let got = fetch(&mut client(&env, &home), &object(&data), &home);
    assert!(got == data, "the server holds other bytes");
}

#[test]
fn a_git_push_refused_by_a_front_names_the_file_and_the_part_size() {
    let env = common::start();
    let data = noise(12 * MIB, 2);
    let dir = git_home(&env, &data);
    env.ok(
        &dir,
        "alice",
        &["config", "set", "upload_part_size", "8MiB"],
    );
    env.front.cap(Some(5 * MIB));

    let err = env.fails(&dir, "alice", &["push", "origin", "main"]);
    let seen = env.front.take();
    let refused = patches(&seen, &err);
    assert!(refused.iter().all(|s| s.status == 413), "{refused:?}");
    assert!(err.contains("Source/big.bin (12.0 MiB)"), "{err}");
    assert!(err.contains("in front of"), "{err}");
    assert!(err.contains("upload_part_size"), "{err}");

    env.ok(
        &dir,
        "alice",
        &["config", "set", "upload_part_size", "4MiB"],
    );
    env.front.cap(Some(3 * MIB));
    let err = env.fails(&dir, "alice", &["push", "origin", "main"]);
    assert!(
        err.contains("must allow at least 4.0 MiB per request"),
        "{err}"
    );
    assert!(!err.contains("upload_part_size"), "no lower value: {err}");

    env.front.cap(Some(5 * MIB));
    env.front.take();
    env.ok(&dir, "alice", &["push", "origin", "main"]);
    let seen = env.front.take();
    assert!(largest(&seen) <= 4 * MIB, "{seen:?}");
    let home = env.dir("home");
    let got = fetch(&mut client(&env, &home), &object(&data), &home);
    assert!(got == data, "the server holds other bytes");
}

#[test]
fn a_front_that_refuses_a_whole_object_is_not_blamed_on_the_part_size() {
    let env = common::start();
    let dir = git_home(&env, &noise(2 * MIB, 3));
    run(&dir, &["config", "lfs.tustransfers", "false"]);
    env.front.cap(Some(MIB));

    let err = env.fails(&dir, "alice", &["push", "origin", "main"]);
    assert!(err.contains("Source/big.bin (2.0 MiB)"), "{err}");
    assert!(err.contains("in front of"), "{err}");
    assert!(err.contains("each object in one request"), "{err}");
    assert!(err.contains("docs/deployment/operations.md"), "{err}");
    assert!(!err.contains("upload_part_size"), "{err}");
}

#[test]
fn the_part_size_is_the_users_unless_the_repository_sets_one() {
    let env = common::start();
    let data = noise(9 * MIB, 4);
    let dir = git_home(&env, &data);
    env.ok(
        &dir,
        "alice",
        &["config", "set", "--global", "upload_part_size", "4MiB"],
    );
    env.front.record();
    env.ok(&dir, "alice", &["lfs", "push", "origin"]);
    let seen = env.front.take();
    let sizes: Vec<usize> = patches(&seen, "").iter().map(|s| s.size).collect();
    assert_eq!(sizes, [4 * MIB, 4 * MIB, MIB]);

    let local = dir.join(".pyn/local_only");
    fs::create_dir_all(&local).unwrap();
    fs::write(local.join("config.toml"), "upload_part_size = \"1MiB\"\n").unwrap();
    let err = env.fails(&dir, "alice", &["lfs", "push", "origin"]);
    assert!(
        err.contains("upload_part_size is at least 4.0 MiB"),
        "{err}"
    );
}
