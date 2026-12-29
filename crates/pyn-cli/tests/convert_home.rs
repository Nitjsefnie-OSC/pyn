//! `pyn convert --home git`: a pyn server workspace becomes a git home with the server's history, compared with the
//! server's own commits. Real git is the oracle in one test, for semantics only.

use crate::common;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::{Env, REPO, start};
use pyn_gitwork::Repo;
use pyn_object::{FileMode, Kind, ObjectId};
use pyn_proto as api;

fn clone(env: &Env, name: &str) -> PathBuf {
    let ws = env.dir(name);
    env.ok(
        &env.dir("home"),
        "alice",
        &[
            "clone",
            "--local-store",
            &env.source(REPO),
            ws.to_str().unwrap(),
        ],
    );
    pyn_git::canonicalize(&ws).unwrap()
}

fn commit(env: &Env, ws: &Path, path: &str, bytes: &[u8], message: &str) {
    let file = ws.join(path);
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).unwrap();
    }
    if file.exists() {
        let mut perms = std::fs::metadata(&file).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        std::fs::set_permissions(&file, perms).unwrap();
    }
    std::fs::write(&file, bytes).unwrap();
    env.ok(ws, "alice", &["add", path]);
    env.ok(ws, "alice", &["commit", "-m", message]);
    env.ok(ws, "alice", &["push"]);
}

/// Two branches, a merge commit, a file with several revisions and a binary file.
fn fixture() -> (Env, PathBuf) {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one\n", None);
    env.seed("alice", "Source/a.cpp", "one\ntwo\n", Some(1));
    env.seed("alice", "Source/b.cpp", "bee\n", None);
    let ws = clone(&env, "ws");
    env.server_branch(&ws, "alice", "feature");
    let binary: Vec<u8> = (0..=255u8).chain([0, 0, 255, 10, 13]).collect();
    commit(&env, &ws, "assets/blob.bin", &binary, "binary on feature");
    commit(
        &env,
        &ws,
        "Source/a.cpp",
        b"one\ntwo\nthree\n",
        "a on feature",
    );
    env.ok(&ws, "alice", &["switch", "main"]);
    commit(&env, &ws, "Source/b.cpp", b"bee from main\n", "b on main");
    env.ok(
        &ws,
        "alice",
        &["merge", "feature", "-m", "bring in feature"],
    );
    commit(
        &env,
        &ws,
        "Source/c.cpp",
        b"after merge\n",
        "after the merge",
    );
    (env, ws)
}

struct Server {
    heads: BTreeMap<String, String>,
    bodies: HashMap<String, Vec<u8>>,
}

fn server_state(env: &Env) -> Server {
    let client = reqwest::blocking::Client::new();
    let mut state = Server {
        heads: BTreeMap::new(),
        bodies: HashMap::new(),
    };
    let mut cursor: Option<String> = None;
    loop {
        let page: api::FetchResponse = client
            .post(format!("{}/v1/repos/{REPO}/fetch", env.url))
            .header("x-pyn-user", "alice")
            .json(&api::FetchRequest {
                cursor: cursor.take(),
                ..Default::default()
            })
            .send()
            .unwrap()
            .json()
            .unwrap();
        for r in page.refs {
            if let Some(h) = r.head {
                state.heads.insert(r.branch, h);
            }
        }
        for c in page.commits {
            state.bodies.insert(c.id, STANDARD.decode(c.data).unwrap());
        }
        match page.next {
            Some(n) => cursor = Some(n),
            None => return state,
        }
    }
}

fn open(ws: &Path) -> Repo {
    Repo::open(ws, None, None).unwrap()
}

fn id(hex: &str) -> ObjectId {
    ObjectId::parse(hex).unwrap()
}

/// Every file under `dir` with its bytes, to prove a failed command changed nothing.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if e.file_type().unwrap().is_dir() {
                stack.push(p.clone());
                out.insert(p, Vec::new());
            } else {
                out.insert(p.clone(), std::fs::read(&p).unwrap_or_default());
            }
        }
    }
    // Empty files that stay behind once a command that changes the workspace has run.
    let state = dir.join(".pyn/local_only/state");
    for lock in ["workspace.lock", "refs.lock"] {
        assert!(
            out.remove(&state.join(lock))
                .is_none_or(|text| text.is_empty())
        );
    }
    out
}

fn convert(env: &Env, ws: &Path) {
    env.ok(ws, "alice", &["convert", "--home", "git", "--yes"]);
}

#[test]
fn history_survives_with_the_servers_ids() {
    let (env, ws) = fixture();
    let server = server_state(&env);
    assert!(server.heads.len() >= 2 && server.bodies.len() >= 8);
    convert(&env, &ws);

    let repo = open(&ws);
    assert_eq!(repo.algorithm(), pyn_object::Algorithm::Sha256);
    let branches: BTreeMap<String, String> = repo
        .refs()
        .list("refs/heads/")
        .unwrap()
        .into_iter()
        .map(|(n, i)| (n.trim_start_matches("refs/heads/").to_string(), i.to_hex()))
        .collect();
    assert_eq!(branches, server.heads);
    assert_eq!(repo.head().unwrap().id(), Some(id(&server.heads["main"])));

    let mut seen = HashSet::new();
    let mut queue: Vec<ObjectId> = server.heads.values().map(|h| id(h)).collect();
    let mut merges = 0;
    while let Some(c) = queue.pop() {
        if !seen.insert(c) {
            continue;
        }
        let object = repo.objects().read(&c).unwrap();
        assert_eq!(object.kind, Kind::Commit);
        assert_eq!(object.data, server.bodies[&c.to_hex()], "commit {c}");
        let parsed = repo.commit(&c).unwrap();
        merges += usize::from(parsed.parents.len() > 1);
        queue.extend(parsed.parents);
        let mut trees = vec![parsed.tree];
        while let Some(t) = trees.pop() {
            for e in repo.tree(&t).unwrap() {
                if e.mode == FileMode::Tree {
                    trees.push(e.id);
                } else {
                    let blob = repo.objects().read(&e.id).unwrap();
                    assert_eq!(blob.kind, Kind::Blob);
                }
            }
        }
    }
    assert_eq!(seen.len(), server.bodies.len());
    assert!(merges >= 1);

    let on_main = repo
        .flatten(
            Some(&repo.commit(&id(&server.heads["main"])).unwrap().tree),
            &Default::default(),
        )
        .unwrap();
    let binary = repo
        .blob(&on_main[b"assets/blob.bin".as_slice()].id)
        .unwrap();
    assert_eq!(
        binary,
        (0..=255u8).chain([0, 0, 255, 10, 13]).collect::<Vec<u8>>()
    );
}

#[test]
fn the_workspace_is_a_clean_git_home_afterwards() {
    let (env, ws) = fixture();
    std::fs::write(ws.join("Source/b.cpp"), "edited after\n").unwrap();
    convert(&env, &ws);
    assert!(ws.join(".git").is_dir() && !ws.join(".git.pyn-convert").exists());
    assert_eq!(
        std::fs::read_to_string(ws.join(".pyn/local_only/repo.toml")).unwrap(),
        "repo_tool = \"git\"\n"
    );
    assert!(!ws.join(".pyn/local_only/state").exists());
    let status = env.ok(&ws, "alice", &["status", "--short"]);
    assert_eq!(status, " M Source/b.cpp\n");
    std::fs::write(ws.join("Source/b.cpp"), "bee from main\n").unwrap();
    assert_eq!(env.ok(&ws, "alice", &["status", "--short"]), "");
    let log = env.ok(&ws, "alice", &["log", "--oneline"]);
    assert!(log.contains("after the merge"), "{log}");
    assert!(env.ok(&ws, "alice", &["branch"]).contains("feature"));
    env.ok(&ws, "alice", &["switch", "feature"]);
    assert_eq!(
        std::fs::read_to_string(ws.join("Source/a.cpp")).unwrap(),
        "one\ntwo\nthree\n"
    );
}

#[test]
fn unpublished_local_commits_are_kept() {
    let (env, ws) = fixture();
    env.ok(&ws, "alice", &["pull"]);
    std::fs::write(ws.join("Source/local.cpp"), "local\n").unwrap();
    env.ok(&ws, "alice", &["add", "Source/local.cpp"]);
    env.ok(&ws, "alice", &["commit", "-m", "only local"]);
    let out = env.ok(&ws, "alice", &["convert", "--home", "git", "--yes"]);
    assert!(out.contains("unpublished local"), "{out}");
    assert!(
        env.ok(&ws, "alice", &["log", "--oneline"])
            .contains("only local")
    );
    assert_eq!(env.ok(&ws, "alice", &["status", "--short"]), "");
}

fn write(ws: &Path, path: &str, text: &str) {
    let file = ws.join(path);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, text).unwrap();
}

/// The commit, and the tagger and message of an annotated tag, that tag `name` of the git repository at `ws` has.
fn tag(ws: &Path, name: &str) -> (ObjectId, Option<(String, String)>) {
    let repo = open(ws);
    let id = repo.refs().resolve(&format!("refs/tags/{name}")).unwrap();
    let object = repo.objects().read(&id.unwrap()).unwrap();
    if object.kind == Kind::Commit {
        return (id.unwrap(), None);
    }
    let tag = pyn_object::Tag::parse(repo.algorithm(), &object.data).unwrap();
    assert_eq!(
        (tag.kind, tag.name.as_slice()),
        (Kind::Commit, name.as_bytes())
    );
    let text = |bytes: &[u8]| String::from_utf8(bytes.to_vec()).unwrap();
    (
        tag.object,
        Some((text(&tag.tagger.unwrap().name), text(&tag.message))),
    )
}

/// Makes a tag on the server through its API.
fn server_tag(env: &Env, name: &str, target: &str, message: Option<&str>) {
    let made = reqwest::blocking::Client::new()
        .post(format!("{}/v1/repos/{REPO}/tags", env.url))
        .header("x-pyn-user", "alice")
        .json(&api::CreateTagRequest {
            name: name.into(),
            target: Some(target.into()),
            message: message.map(Into::into),
            force: false,
        })
        .send()
        .unwrap();
    assert!(made.status().is_success(), "{name}: {}", made.status());
}

#[test]
fn the_servers_tags_come_along() {
    let (env, ws) = fixture();
    let on = |args: &[&str]| env.ok(&ws, "alice", args);
    let main = server_state(&env).heads["main"].clone();
    let head = id(&main);
    server_tag(&env, "plain", &main, None);
    server_tag(&env, "rel/1", &main, Some("the first\n\nmore"));
    // the workspace's own tag has its name, on the same commit or on another
    server_tag(&env, "same", &main, None);
    on(&["tag", "same"]);
    server_tag(&env, "clash", &main, None);
    on(&["tag", "clash", "HEAD~1"]);
    server_tag(&env, "dir/tag", &main, None);
    on(&["tag", "dir", "HEAD~1"]);
    // a branch that is gone took its commits along
    env.server_branch(&ws, "alice", "gone");
    commit(&env, &ws, "Source/gone.cpp", b"gone\n", "on gone");
    let gone = server_state(&env).heads["gone"].clone();
    server_tag(&env, "lost", &gone, None);
    on(&["switch", "main"]);
    on(&["push", "--delete", "gone"]);
    on(&["branch", "-D", "gone"]);

    let out = on(&["convert", "--home", "git", "--yes"]);
    let listed = out
        .split_once("Tags that are on the server only:\n")
        .expect(&out);
    let left: Vec<&str> = listed
        .1
        .lines()
        .take_while(|l| l.starts_with("  "))
        .collect();
    assert_eq!(left.len(), 3, "{out}");
    assert_eq!(left[0], "  clash: this workspace has its own tag 'clash'");
    assert_eq!(left[1], "  dir/tag: this workspace has its own tag 'dir'");
    assert!(
        left[2].starts_with("  lost: ") && left[2].ends_with("which is on no branch"),
        "{out}"
    );
    assert!(out.contains(" 5 tags,"), "{out}");
    assert_eq!(on(&["tag"]), "clash\ndir\nplain\nrel/1\nsame\n");
    let repo = open(&ws);
    let noted = repo.refs().resolve("refs/tags/rel/1").unwrap().unwrap();
    let body = repo.objects().read(&noted).unwrap().data;
    let tagger = pyn_object::Tag::parse(repo.algorithm(), &body)
        .unwrap()
        .tagger
        .unwrap();
    assert_eq!(
        tagger.offset_minutes, 0,
        "as `pyn fetch` builds it, so the ids agree"
    );
    assert_eq!(tag(&ws, "plain"), (head, None));
    assert_eq!(tag(&ws, "same"), (head, None));
    let said = ("alice".to_string(), "the first\n\nmore\n".to_string());
    assert_eq!(tag(&ws, "rel/1"), (head, Some(said)));
}

#[test]
fn server_tags_that_differ_only_in_case_do_not_stop_the_conversion() {
    let (env, ws) = fixture();
    let main = server_state(&env).heads["main"].clone();
    server_tag(&env, "case", &main, None);
    server_tag(&env, "Case", &main, Some("upper"));
    let folds = ws.join(".PYN").exists();

    let out = env.ok(&ws, "alice", &["convert", "--home", "git", "--yes"]);
    let made = if folds { 1 } else { 2 };
    assert!(out.contains(&format!(" {made} tags,")), "{out}");
    assert_eq!(
        out.contains("Tags that are on the server only:"),
        folds,
        "{out}"
    );
}

#[test]
fn a_tag_on_a_commit_no_branch_holds_keeps_its_files() {
    let (env, ws) = fixture();
    let on = |args: &[&str]| env.ok(&ws, "alice", args);
    let tags = [
        ("light", &["tag", "light"][..]),
        ("noted", &["tag", "-m", "a note", "noted"]),
    ];
    for (name, make) in tags {
        write(&ws, "Source/only.cpp", &format!("only in {name}\n"));
        on(&["add", "Source/only.cpp"]);
        on(&["commit", "-m", name]);
        on(make);
        on(&["reset", "--hard", "--yes", "HEAD~1"]);
    }
    on(&["convert", "--home", "git", "--yes"]);
    let repo = open(&ws);
    for (name, _) in tags {
        let (commit, _) = tag(&ws, name);
        let files = repo
            .flatten(
                Some(&repo.commit(&commit).unwrap().tree),
                &pyn_gitwork::Pathspec::default(),
            )
            .unwrap();
        let file = files[&b"Source/only.cpp"[..]].id;
        let kept = repo.objects().read_opt(&file).unwrap().map(|o| o.data);
        let text = format!("only in {name}\n").into_bytes();
        assert_eq!(kept, Some(text), "the file of '{name}'");
    }
}

#[test]
fn the_ignore_rules_become_gits() {
    let (env, ws) = fixture();
    write(&ws, ".pyn/ignore", "build/\n*.log\n!keep.log\n");
    write(&ws, ".pyn/local_only/ignore", ".git/\nnotes.txt\n");
    for file in ["build/out.o", "x.log", "keep.log", "notes.txt"] {
        write(&ws, file, "data\n");
    }
    convert(&env, &ws);
    assert_eq!(
        std::fs::read_to_string(ws.join(".gitignore")).unwrap(),
        "build/\n*.log\n!keep.log\n/.pyn/\n"
    );
    let exclude = std::fs::read_to_string(ws.join(".git/info/exclude")).unwrap();
    assert!(
        exclude.contains("notes.txt\n") && !exclude.contains(".git/"),
        "{exclude}"
    );
    assert_eq!(
        env.ok(&ws, "alice", &["status", "--short"]),
        "?? .gitignore\n?? keep.log\n"
    );
}

#[test]
fn an_existing_gitignore_is_not_changed() {
    let (env, ws) = fixture();
    commit(&env, &ws, ".gitignore", b"mine\n", "my gitignore");
    write(&ws, ".pyn/ignore", "*.log\n");
    write(&ws, "x.log", "data\n");
    let out = env.ok(&ws, "alice", &["convert", "--home", "git", "--yes"]);
    assert!(out.contains(".gitignore was kept"), "{out}");
    assert_eq!(std::fs::read(ws.join(".gitignore")).unwrap(), b"mine\n");
    assert_eq!(env.ok(&ws, "alice", &["status", "--short"]), "");
}

#[cfg(unix)]
#[test]
fn ignore_files_that_are_symlinks_are_neither_read_nor_written() {
    let (env, ws) = fixture();
    let outside = env.dir("outside");
    write(&outside, "rules", "*.log\n");
    std::fs::create_dir_all(ws.join(".pyn")).unwrap();
    std::os::unix::fs::symlink(outside.join("rules"), ws.join(".pyn/ignore")).unwrap();
    std::os::unix::fs::symlink(outside.join("made"), ws.join(".gitignore")).unwrap();
    write(&ws, "x.log", "data\n");
    convert(&env, &ws);
    assert!(!outside.join("made").exists());
    let exclude = std::fs::read_to_string(ws.join(".git/info/exclude")).unwrap();
    assert!(!exclude.contains("*.log"), "{exclude}");
}

#[test]
fn without_yes_and_without_a_terminal_it_refuses() {
    let (env, ws) = fixture();
    let before = snapshot(&ws);
    let out = env.run(&ws, "alice", &["convert", "--home", "git"]);
    assert_eq!(out.status.code(), Some(128));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("no terminal") && err.contains("--yes"),
        "{err}"
    );
    assert!(
        err.contains("locks") && err.contains("revision numbers"),
        "{err}"
    );
    assert_eq!(snapshot(&ws), before);
}

#[cfg(unix)]
#[test]
fn nothing_is_written_or_removed_through_a_link() {
    let (env, ws) = fixture();
    let outside = env.dir("outside");
    for name in [
        ".pyn",
        ".pyn/local_only",
        ".pyn/local_only/state",
        ".pyn/local_only/store",
    ] {
        let (at, moved) = (ws.join(name), outside.join("moved"));
        std::fs::rename(&at, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &at).unwrap();
        let before = snapshot(&moved);
        let out = env.run(&ws, "alice", &["convert", "--home", "git", "--yes"]);
        assert_eq!(out.status.code(), Some(128), "{name}");
        assert_eq!(snapshot(&moved), before, "{name}");
        assert!(!ws.join(".git").exists(), "{name}");
        std::fs::remove_file(&at).unwrap();
        std::fs::rename(&moved, &at).unwrap();
    }
    let (marker, target) = (ws.join(".pyn/local_only/repo.toml"), outside.join("marker"));
    let _ = std::fs::remove_file(&marker);
    std::fs::write(&target, "repo_tool = \"pyn\"\n").unwrap();
    std::os::unix::fs::symlink(&target, &marker).unwrap();
    let out = env.run(&ws, "alice", &["convert", "--home", "git", "--yes"]);
    assert_eq!(out.status.code(), Some(128));
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "repo_tool = \"pyn\"\n"
    );
    assert!(!ws.join(".git").exists());
}

#[test]
fn outside_a_server_workspace_it_fails() {
    let env = start();
    let dir = env.dir("empty");
    let out = env.run(&dir, "alice", &["convert", "--home", "git", "--yes"]);
    assert_eq!(out.status.code(), Some(128));
    assert!(!dir.join(".git").exists());
}

pub(crate) struct Proxy {
    pub url: String,
    pub fail: Arc<AtomicBool>,
}

/// Passes requests on to `upstream`; while `fail` is set, one that holds `what` gets a 500.
pub(crate) fn proxy(upstream: &str, what: &'static str) -> Proxy {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let fail = Arc::new(AtomicBool::new(false));
    let (flag, upstream) = (fail.clone(), upstream.to_string());
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let (flag, upstream) = (flag.clone(), upstream.clone());
            std::thread::spawn(move || relay(conn, &upstream, &flag, what));
        }
    });
    Proxy { url, fail }
}

fn dechunk(mut body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(at) = body.windows(2).position(|w| w == b"\r\n") {
        let size = std::str::from_utf8(&body[..at]).unwrap();
        let size = usize::from_str_radix(size, 16).unwrap();
        if size == 0 {
            break;
        }
        out.extend_from_slice(&body[at + 2..at + 2 + size]);
        body = &body[at + 4 + size..];
    }
    out
}

fn relay(mut conn: TcpStream, upstream: &str, fail: &AtomicBool, what: &str) {
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    let (head_end, length) = loop {
        let n = conn.read(&mut buf).unwrap();
        raw.extend_from_slice(&buf[..n]);
        if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&raw[..at]).to_ascii_lowercase();
            let length = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .map_or(0, |v| v.trim().parse::<usize>().unwrap());
            let chunked = head.contains("transfer-encoding: chunked");
            break (at + 4, (!chunked).then_some(length));
        }
    };
    while length.map_or(!raw.ends_with(b"0\r\n\r\n"), |l| raw.len() < head_end + l) {
        let n = conn.read(&mut buf).unwrap();
        raw.extend_from_slice(&buf[..n]);
    }
    if length.is_none() {
        let decoded = dechunk(&raw[head_end..]);
        raw.truncate(head_end);
        raw.extend(decoded);
    }
    let head = String::from_utf8_lossy(&raw[..head_end]).into_owned();
    let mut lines = head.lines();
    let mut first = lines.next().unwrap().split(' ');
    let (method, path) = (first.next().unwrap(), first.next().unwrap());
    if fail.load(Ordering::SeqCst) && String::from_utf8_lossy(&raw).contains(what) {
        let _ = write!(
            conn,
            "HTTP/1.1 500 X\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
        );
        return;
    }
    let client = reqwest::blocking::Client::new();
    let mut req = client.request(
        reqwest::Method::from_bytes(method.as_bytes()).unwrap(),
        format!("{upstream}{path}"),
    );
    for line in lines.filter(|l| !l.is_empty()) {
        let (k, v) = line.split_once(": ").unwrap();
        if !["host", "content-length", "connection", "transfer-encoding"]
            .contains(&k.to_ascii_lowercase().as_str())
        {
            req = req.header(k, v);
        }
    }
    let resp = req.body(raw[head_end..].to_vec()).send().unwrap();
    let status = resp.status().as_u16();
    let ctype = resp
        .headers()
        .get("content-type")
        .map_or("application/octet-stream".to_string(), |v| {
            v.to_str().unwrap().to_string()
        });
    let body = resp.bytes().unwrap();
    let _ = write!(
        conn,
        "HTTP/1.1 {status} X\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    let _ = conn.write_all(&body);
}

#[test]
fn a_server_error_midway_leaves_the_workspace_as_it_was() {
    let (env, _) = fixture();
    let proxy = proxy(&env.url, "/objects/");
    let ws = env.dir("via-proxy");
    let config = env.dir("proxy-config");
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_pyn"))
            .args(args)
            .current_dir(&ws)
            .env("PYN_SERVER", &proxy.url)
            .env("PYN_USER", "alice")
            .env("PYN_CONFIG_DIR", &config)
            .env("TZ", "UTC")
            .env_remove("PYN_TOKEN")
            .env_remove("PYN_DIR")
            .env("PYN_REPO", REPO)
            .output()
            .unwrap()
    };
    let cloned = run(&[
        "clone",
        "--local-store",
        &format!("{}/{REPO}", proxy.url),
        ".",
    ]);
    assert!(
        cloned.status.success(),
        "{}",
        String::from_utf8_lossy(&cloned.stderr)
    );
    let before = snapshot(&ws);
    proxy.fail.store(true, Ordering::SeqCst);
    let out = run(&["convert", "--home", "git", "--yes"]);
    assert!(!out.status.success());
    assert!(!ws.join(".git").exists() && !ws.join(".git.pyn-convert").exists());
    assert_eq!(snapshot(&ws), before);

    proxy.fail.store(false, Ordering::SeqCst);
    let out = run(&["convert", "--home", "git", "--yes"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn git(ws: &Path, args: &[&str]) -> String {
    let out = Command::new(crate::gitsrv::program("git"))
        .arg("-C")
        .arg(ws)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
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

#[test]
fn real_git_reads_the_result() {
    let (env, ws) = fixture();
    let server = server_state(&env);
    convert(&env, &ws);
    git(&ws, &["fsck", "--strict"]);
    assert_eq!(
        git(&ws, &["rev-parse", "--show-object-format"]).trim(),
        "sha256"
    );
    let listed: BTreeSet<String> = git(&ws, &["log", "--all", "--format=%H"])
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        listed,
        server.bodies.keys().cloned().collect::<BTreeSet<_>>()
    );
    assert_eq!(git(&ws, &["status", "--porcelain"]), "");
}

#[test]
fn conversion_decides_which_files_the_converted_index_trusts() {
    let env = start();
    env.seed("alice", ".gitattributes", "*.txt text\n", None);
    env.seed("alice", "crlf.txt", "a\r\nb\r\n", None);
    env.seed("alice", "lf.txt", "a\nb\n", None);
    let ws = clone(&env, "ws");
    let home = env.dir("gitconfig-home");
    std::fs::write(home.join(".gitconfig"), "[core]\n\tautocrlf = true\n").unwrap();
    let home_str = home.to_str().unwrap();
    let out = env.run_with_vars(
        &ws,
        "alice",
        &["convert", "--home", "git", "--yes"],
        "UTC",
        &[("HOME", home_str)],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let index = open(&ws).read_index().unwrap();
    let entry = |name: &str| {
        index
            .entries
            .iter()
            .find(|e| e.path == name.as_bytes())
            .unwrap()
    };
    // A file whose converted form is the committed blob keeps its stat data; one that differs gets none.
    assert_eq!(entry("lf.txt").size, 4);
    assert_ne!(entry("lf.txt").mtime, pyn_git::Timestamp::default());
    assert_eq!(entry("crlf.txt").size, 0);
    assert_eq!(entry("crlf.txt").mtime, pyn_git::Timestamp::default());
    let status = |tool: &mut Command| {
        let out = tool
            .current_dir(&ws)
            .env("HOME", &home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_CONFIG_GLOBAL")
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let want = status(Command::new(crate::gitsrv::program("git")).args(["status", "--porcelain"]));
    let got = status(Command::new(env!("CARGO_BIN_EXE_pyn")).args(["status", "--porcelain"]));
    assert_eq!(want, " M crlf.txt\n");
    assert_eq!(got, want);
}

#[test]
fn work_trees_keep_working_after_the_conversion_and_git_reads_them() {
    let (env, ws) = fixture();
    convert(&env, &ws);
    let linked = env.dir("linked");
    env.ok(
        &ws,
        "alice",
        &["worktree", "add", "-b", "side", linked.to_str().unwrap()],
    );
    assert!(linked.join("Source/a.cpp").is_file());
    let listed = git(&ws, &["worktree", "list", "--porcelain"]);
    assert!(listed.contains("branch refs/heads/side"), "{listed}");
    assert_eq!(git(&linked, &["status", "--porcelain"]), "");
    git(&ws, &["fsck", "--strict"]);
    let ours = env.ok(&ws, "alice", &["worktree", "list"]);
    assert!(ours.contains("[side]") && ours.contains("[main]"), "{ours}");
    env.ok(
        &ws,
        "alice",
        &["worktree", "remove", linked.to_str().unwrap()],
    );
    assert_eq!(
        git(&ws, &["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        1
    );
}

#[test]
fn linked_work_trees_stop_the_conversion_until_they_are_removed() {
    let (env, ws) = fixture();
    let linked = env.dir("linked");
    env.ok(
        &ws,
        "alice",
        &["worktree", "add", "-b", "side", linked.to_str().unwrap()],
    );
    let err = env.fails(&ws, "alice", &["convert", "--home", "git", "--yes"]);
    assert!(err.contains("linked work trees"), "{err}");
    assert!(ws.join(".pyn/local_only/store").is_dir());
    let err = env.fails(&linked, "alice", &["convert", "--home", "git", "--yes"]);
    assert!(err.contains("linked work trees"), "{err}");
    env.ok(
        &ws,
        "alice",
        &["worktree", "remove", linked.to_str().unwrap()],
    );
    convert(&env, &ws);
}
