//! A workspace never materializes a path that is not safe to write, and never writes through a link: checked against
//! a server that lists such paths, with the work tree and state left as they were. The server refuses to store them, so
//! a forwarding proxy swaps a stored placeholder path for the unsafe one in the file listing, JSON or packed.
#![cfg(unix)]

use crate::common;

use std::collections::BTreeMap;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, Response};
use common::{Env, REPO, start};

const PLACEHOLDER: &str = "Source/zz.txt";

/// Forwards to `target`, replacing `PLACEHOLDER` with `bad` in file listings. Returns its base URL.
fn listing_proxy(target: &str, bad: &str) -> String {
    let target = target.to_string();
    let bad = serde_json::to_string(bad).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let client = Arc::new(reqwest::blocking::Client::new());
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            let handler = move |req: Request<Body>| {
                let (client, target, bad) = (client.clone(), target.clone(), bad.clone());
                async move {
                    let (parts, body) = req.into_parts();
                    let bytes = to_bytes(body, usize::MAX).await.unwrap();
                    tokio::task::spawn_blocking(move || {
                        let url = format!("{target}{}", parts.uri.path_and_query().unwrap());
                        let mut up = client.request(parts.method.clone(), url);
                        for (k, v) in &parts.headers {
                            if k != "host" && k != "content-length" {
                                up = up.header(k, v);
                            }
                        }
                        let resp = up.body(bytes.to_vec()).send().unwrap();
                        let status = resp.status().as_u16();
                        let ctype = resp.headers().get("content-type").cloned();
                        let mut data = resp.bytes().unwrap().to_vec();
                        let swap = |text: &[u8]| {
                            String::from_utf8(text.to_vec())
                                .unwrap()
                                .replace(&format!("\"{PLACEHOLDER}\""), &bad)
                                .into_bytes()
                        };
                        if parts.uri.path().ends_with("/files") {
                            data = swap(&data);
                        }
                        if parts.uri.path().ends_with("/fetch/packed") && status == 200 {
                            let frames =
                                pyn_pack::PackReader::new(data.as_slice(), 1 << 30).unwrap();
                            let mut pack = pyn_pack::PackWriter::new(Vec::new()).unwrap();
                            for frame in frames {
                                let frame = frame.unwrap();
                                let body = match frame.kind {
                                    pyn_pack::FrameKind::Meta => swap(&frame.body),
                                    _ => frame.body,
                                };
                                pack.object(frame.kind, &body).unwrap();
                            }
                            data = pack.finish().unwrap();
                        }
                        let mut out = Response::builder().status(status);
                        if let Some(ctype) = ctype {
                            out = out.header("content-type", ctype);
                        }
                        out.body(Body::from(data)).unwrap()
                    })
                    .await
                    .unwrap()
                }
            };
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            tx.send(listener.local_addr().unwrap()).unwrap();
            axum::serve(listener, Router::new().fallback(handler))
                .await
                .unwrap();
        });
    });
    format!("http://{}", rx.recv().unwrap())
}

fn run_via(env: &Env, server: &str, cwd: &Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_pyn"))
        .args(args)
        .current_dir(cwd)
        .env("PYN_SERVER", server)
        .env("PYN_USER", "alice")
        .env("PYN_CONFIG_DIR", env.dir("config"))
        .env("TZ", "UTC")
        .env("PYN_REPO", REPO)
        .env_remove("PYN_TOKEN")
        .env_remove("PYN_DIR")
        .output()
        .unwrap()
}

/// Whether the real server refuses to store `path`.
fn server_refuses(env: &Env, path: &str) -> bool {
    let resp = reqwest::blocking::Client::new()
        .post(format!("{}/v1/repos/{REPO}/checkin", env.url))
        .header("x-pyn-user", "alice")
        .json(&serde_json::json!({"path": path, "content": "0".repeat(40), "message": "m"}))
        .send()
        .unwrap();
    let body: serde_json::Value = resp.json().unwrap();
    body["code"] == "invalid_path"
}

fn clone_to(env: &Env, name: &str) -> PathBuf {
    let ws = env.dir(name);
    env.ok(
        &env.dir("home"),
        "alice",
        &["clone", &env.source(REPO), ws.to_str().unwrap()],
    );
    pyn_git::canonicalize(&ws).unwrap()
}

fn snapshot(root: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in read {
            let path = entry.unwrap().path();
            let rel = path.strip_prefix(root).unwrap().display().to_string();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                stack.push(path);
            } else if meta.file_type().is_symlink() {
                out.insert(
                    rel,
                    format!("-> {}", std::fs::read_link(&path).unwrap().display()),
                );
            } else {
                out.insert(rel, std::fs::read_to_string(&path).unwrap_or_default());
            }
        }
    }
    // Stays behind empty once a command that changes the workspace has run.
    out.remove(".pyn/local_only/state/workspace.lock");
    out
}

/// Paths in the local state of a `.pyn` folder, at the root and below it.
const LOCAL_STATE: [&str; 10] = [
    ".pyn/local_only/config.toml",
    ".pyn/Local_Only/config.toml",
    ".pyn/local_only./config.toml",
    ".pyn/LOCAL_~1/config.toml",
    "sub/.pyn/local_only/config.toml",
    "a/b/.PYN/Local_Only/config.toml",
    "sub/.pyn./local_only./config.toml",
    "sub/PYN~1/LOCAL_~1/config.toml",
    "sub/PY1A2B~1/local_only/repo.toml",
    "sub/.pyn/local_only/state/files.toml",
];

const UNSAFE: [&str; 4] = [
    "sub/.git/config",
    ".GIT/hooks/x",
    "docs/git~1/x",
    "notes/a\u{1b}[2Jb.txt",
];

#[test]
fn clone_refuses_a_listing_with_an_unsafe_path_before_creating_anything() {
    for bad in UNSAFE {
        let env = start();
        env.seed("alice", "Source/ok.txt", "fine", None);
        env.seed("alice", PLACEHOLDER, "payload", None);
        let proxy = listing_proxy(&env.url, bad);
        let ws = env.dir("clones").join("ws");
        let out = run_via(
            &env,
            &proxy,
            &env.dir("home"),
            &["clone", &format!("{proxy}/{REPO}"), ws.to_str().unwrap()],
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{bad}");
        assert!(err.contains("refusing path"), "{bad}: {err}");
        assert!(!ws.exists(), "{bad}: nothing is created");
    }
}

#[test]
fn update_refuses_the_whole_plan_when_one_path_is_unsafe() {
    for bad in UNSAFE {
        let env = start();
        env.seed("alice", "Source/ok.txt", "one", None);
        let ws = clone_to(&env, "ws");
        env.seed("alice", "Source/ok.txt", "two", Some(1));
        env.seed("alice", PLACEHOLDER, "payload", None);
        let before = snapshot(&ws);
        let state = std::fs::read_to_string(ws.join(".pyn/local_only/state/files.toml")).unwrap();
        let proxy = listing_proxy(&env.url, bad);
        let out = run_via(&env, &proxy, &ws, &["update"]);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{bad}");
        assert!(err.contains("refusing path"), "{bad}: {err}");
        assert_eq!(snapshot(&ws), before, "{bad}");
        assert_eq!(
            std::fs::read_to_string(ws.join(".pyn/local_only/state/files.toml")).unwrap(),
            state
        );
    }
}

#[test]
fn the_server_refuses_to_store_the_paths_the_client_refuses_to_write() {
    let env = start();
    for bad in UNSAFE.into_iter().chain(LOCAL_STATE) {
        assert!(server_refuses(&env, bad), "{bad}");
    }
}

/// Whether the real server refuses to record `path` as a symbolic link.
fn server_refuses_link(env: &Env, path: &str) -> bool {
    let resp = reqwest::blocking::Client::new()
        .post(format!("{}/v1/repos/{REPO}/checkin", env.url))
        .header("x-pyn-user", "alice")
        .json(&serde_json::json!({
            "path": path, "content": "0".repeat(64), "file_mode": "120000", "message": "m"
        }))
        .send()
        .unwrap();
    resp.text().unwrap().contains("symbolic link")
}

#[test]
fn the_server_refuses_a_pyn_folder_recorded_as_a_link_at_any_depth() {
    let env = start();
    for bad in ["sub/.pyn", "a/b/.PYN", "sub/PYN~1", "sub/.pyn."] {
        assert!(server_refuses_link(&env, bad), "{bad}");
    }
    assert!(!server_refuses_link(&env, "sub/.pyn-notes"));
}

#[test]
fn clone_and_update_skip_local_state_a_listing_holds_and_check_out_the_rest() {
    for bad in LOCAL_STATE {
        let env = start();
        env.seed("alice", "Source/ok.txt", "fine", None);
        env.seed("alice", PLACEHOLDER, "payload", None);
        let proxy = listing_proxy(&env.url, bad);
        let ws = env.dir("clones").join("ws");
        let out = run_via(
            &env,
            &proxy,
            &env.dir("home"),
            &["clone", &format!("{proxy}/{REPO}"), ws.to_str().unwrap()],
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{bad}: {err}");
        assert!(err.contains(&format!("{bad:?}")), "{bad}: {err}");
        assert_eq!(
            std::fs::read_to_string(ws.join("Source/ok.txt")).unwrap(),
            "fine"
        );
        let settings = std::fs::read_to_string(ws.join(".pyn/local_only/config.toml")).unwrap();
        assert!(!settings.contains("payload"), "{bad}");
        let nested = bad.rsplit_once('/').map_or(bad, |(dir, _)| dir);
        assert!(
            !ws.join(nested).exists() || nested.starts_with(".pyn"),
            "{bad}"
        );
    }
}

#[test]
fn update_refuses_to_write_through_a_linked_folder() {
    let env = start();
    env.seed("alice", "Source/ok.txt", "one", None);
    let ws = clone_to(&env, "ws");
    let outside = env.dir("outside");
    std::fs::remove_file(ws.join("Source/ok.txt")).unwrap();
    std::fs::remove_dir(ws.join("Source")).unwrap();
    symlink(&outside, ws.join("Source")).unwrap();
    env.seed("alice", "Source/ok.txt", "two", Some(1));
    env.seed("alice", "Source/new.txt", "fresh", None);
    let err = env.fails(&ws, "alice", &["update"]);
    assert!(err.contains("refusing to write through"), "{err}");
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    assert!(
        std::fs::symlink_metadata(ws.join("Source"))
            .unwrap()
            .is_symlink()
    );
}

/// Everything in the folder: names, content and permissions.
fn seen(dir: &Path) -> Vec<(PathBuf, String, u32)> {
    use std::os::unix::fs::PermissionsExt;
    let mut all: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let path = e.unwrap().path();
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            let text = std::fs::read_to_string(&path).unwrap();
            (path, text, mode)
        })
        .collect();
    all.sort();
    all
}

#[test]
fn a_clone_makes_a_link_wherever_it_points() {
    for target in ["../../outside", "/etc/passwd", "a/../../../b", "C:\\x"] {
        let env = start();
        env.seed("alice", "Source/ok.txt", "one", None);
        let seeded = clone_to(&env, "seeded");
        symlink(target, seeded.join("Source/l")).unwrap();
        env.ok(&seeded, "alice", &["add", "Source/l"]);
        env.ok(&seeded, "alice", &["commit", "Source/l", "-m", "link"]);
        env.ok(&seeded, "alice", &["push"]);
        let ws = clone_to(&env, "ws");
        assert_eq!(
            std::fs::read_link(ws.join("Source/l")).unwrap(),
            Path::new(target)
        );
        assert_eq!(env.ok(&ws, "alice", &["status", "--porcelain"]), "");
    }
}

#[test]
fn nothing_outside_changes_through_a_link() {
    let env = start();
    env.seed("alice", "ok.txt", "one", None);
    let outside = env.dir("outside");
    std::fs::write(outside.join("f"), "keep").unwrap();
    let before = seen(&outside);
    let ws = clone_to(&env, "ws");
    let run = |args: &[&str]| {
        env.ok(&ws, "alice", args);
        assert_eq!(seen(&outside), before, "{args:?}");
    };

    // On one branch `out` is a link to the folder and `file` one to its file, on the other they are a folder and a file.
    run(&["switch", "-c", "links"]);
    symlink(&outside, ws.join("out")).unwrap();
    symlink(outside.join("f"), ws.join("file")).unwrap();
    run(&["add", "."]);
    run(&["commit", "-m", "links"]);
    run(&["switch", "-c", "folders", "main"]);
    std::fs::create_dir(ws.join("out")).unwrap();
    std::fs::write(ws.join("out/f"), "in").unwrap();
    std::fs::write(ws.join("out/new"), "in").unwrap();
    std::fs::write(ws.join("file"), "in").unwrap();
    run(&["add", "."]);
    run(&["commit", "-m", "folders"]);
    run(&["branch", "keep"]);
    for _ in 0..2 {
        run(&["switch", "links"]);
        assert!(ws.join("out").is_symlink() && ws.join("file").is_symlink());
        run(&["switch", "folders"]);
        assert_eq!(std::fs::read_to_string(ws.join("out/f")).unwrap(), "in");
        assert!(!ws.join("out").is_symlink() && !ws.join("file").is_symlink());
    }
    run(&["reset", "--hard", "--yes", "links"]);
    run(&["reset", "--hard", "--yes", "HEAD@{1}"]);

    // A link put in the place of the folder by hand.
    for args in [
        &["status"][..],
        &["add", "out/f"],
        &["commit", "-am", "x"],
        &["restore", "out/f"],
        &["reset", "--hard", "--yes"],
        &["reset", "--hard", "--yes", "main"],
        &["stash"],
        &["stash", "-u"],
        &["switch", "main"],
        &["switch", "--force", "main"],
        &["merge", "main"],
        &["rm", "-f", "out/f"],
        &["mv", "out/f", "g"],
    ] {
        env.run(&ws, "alice", &["switch", "--force", "folders"]);
        env.run(&ws, "alice", &["reset", "--hard", "--yes", "keep"]);
        let _ = std::fs::remove_file(ws.join("out"));
        let _ = std::fs::remove_dir_all(ws.join("out"));
        symlink(&outside, ws.join("out")).unwrap();
        env.run(&ws, "alice", args);
        assert_eq!(seen(&outside), before, "{args:?}");
    }
}

/// A link a push turns into a file, a folder or another link is replaced, never written through.
#[test]
fn a_link_that_became_a_file_upstream_is_replaced() {
    for bring in [
        &[&["pull"][..]][..],
        &[&["pull", "--rebase"]],
        &[&["update"]],
        &[&["fetch"], &["merge", "origin/main"]],
    ] {
        let env = start();
        env.seed("alice", "ok.txt", "one", None);
        let outside = env.dir("outside");
        std::fs::write(outside.join("f"), "keep").unwrap();
        let before = seen(&outside);
        let theirs = clone_to(&env, "theirs");
        let links = ["file", "run", "dir", "link"];
        for name in links {
            symlink(outside.join("f"), theirs.join(name)).unwrap();
        }
        symlink(
            theirs.join(".pyn/local_only/config.toml"),
            theirs.join("state"),
        )
        .unwrap();
        env.ok(&theirs, "alice", &["add", "."]);
        env.ok(&theirs, "alice", &["commit", "-m", "links"]);
        env.ok(&theirs, "alice", &["push"]);
        let ws = clone_to(&env, "ws");
        assert!(links.iter().all(|name| ws.join(name).is_symlink()));

        for name in links.iter().chain(&["state"]) {
            std::fs::remove_file(theirs.join(name)).unwrap();
        }
        std::fs::write(theirs.join("file"), "new").unwrap();
        std::fs::write(theirs.join("run"), "new").unwrap();
        std::fs::write(theirs.join("state"), "new").unwrap();
        std::fs::set_permissions(
            theirs.join("run"),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        std::fs::create_dir(theirs.join("dir")).unwrap();
        std::fs::write(theirs.join("dir/f"), "new").unwrap();
        symlink("ok.txt", theirs.join("link")).unwrap();
        let config = std::fs::read(theirs.join(".pyn/local_only/config.toml")).unwrap();
        env.ok(&theirs, "alice", &["add", "-A"]);
        env.ok(&theirs, "alice", &["commit", "-m", "files"]);
        env.ok(&theirs, "alice", &["push"]);

        for args in bring {
            env.ok(&ws, "alice", args);
        }
        assert_eq!(seen(&outside), before, "{bring:?}");
        assert_eq!(
            std::fs::read(theirs.join(".pyn/local_only/config.toml")).unwrap(),
            config,
            "{bring:?}"
        );
        for name in ["file", "run", "state", "dir/f"] {
            assert!(!ws.join(name).is_symlink(), "{bring:?} {name}");
            assert_eq!(std::fs::read_to_string(ws.join(name)).unwrap(), "new");
        }
        assert_eq!(
            std::fs::read_link(ws.join("link")).unwrap(),
            Path::new("ok.txt")
        );
        assert_eq!(env.ok(&ws, "alice", &["status", "--porcelain"]), "");
    }
}

/// The temporary files of a pull take no file's place, and fit beside a name of the greatest length.
#[test]
fn a_pull_leaves_every_other_file_and_takes_the_longest_names() {
    let env = start();
    let (small, large) = ("s".repeat(255), "l".repeat(255));
    env.seed("alice", "a", "one", None);
    let theirs = clone_to(&env, "theirs");
    std::fs::write(theirs.join(&small), "one").unwrap();
    std::fs::write(theirs.join(&large), vec![7u8; 3 << 20]).unwrap();
    std::fs::write(theirs.join("b.pyn-new"), "tracked").unwrap();
    std::fs::write(theirs.join("b"), "one").unwrap();
    env.ok(&theirs, "alice", &["add", "."]);
    env.ok(&theirs, "alice", &["commit", "-m", "long"]);
    env.ok(&theirs, "alice", &["push"]);
    let ws = clone_to(&env, "ws");
    for beside in ["a.pyn-new", "a.pyn-part"] {
        std::fs::write(ws.join(beside), "mine").unwrap();
    }
    for name in ["a", "b", &small] {
        std::fs::write(theirs.join(name), "two").unwrap();
    }
    std::fs::write(theirs.join(&large), vec![8u8; 3 << 20]).unwrap();
    env.ok(&theirs, "alice", &["commit", "-am", "two"]);
    env.ok(&theirs, "alice", &["push"]);
    env.ok(&ws, "alice", &["pull"]);
    for name in ["a", "b", &small] {
        assert_eq!(std::fs::read_to_string(ws.join(name)).unwrap(), "two");
    }
    assert_eq!(std::fs::read(ws.join(&large)).unwrap(), vec![8u8; 3 << 20]);
    assert_eq!(
        env.ok(&ws, "alice", &["status", "--porcelain"]),
        "?? a.pyn-new\n?? a.pyn-part\n"
    );
    for beside in ["a.pyn-new", "a.pyn-part"] {
        assert_eq!(std::fs::read_to_string(ws.join(beside)).unwrap(), "mine");
    }
}

#[test]
fn a_file_that_replaces_a_link_to_a_read_only_file_is_writable() {
    let env = start();
    env.seed("alice", "Source/ok.txt", "one", None);
    let policy = "[meta]\ndefault = \"shared\"\n";
    env.seed("alice", ".pyn/pyn.toml", policy, None);
    let target = env.dir("outside").join("f");
    std::fs::write(&target, "keep").unwrap();
    let mut perms = std::fs::metadata(&target).unwrap().permissions();
    perms.set_readonly(true);
    std::fs::set_permissions(&target, perms).unwrap();
    let ws = clone_to(&env, "ws");
    let run = |args: &[&str]| env.ok(&ws, "alice", args);
    symlink(&target, ws.join("Source/l")).unwrap();
    run(&["add", "Source/l"]);
    run(&["commit", "-m", "link"]);
    run(&["switch", "-c", "t"]);
    std::fs::remove_file(ws.join("Source/l")).unwrap();
    std::fs::write(ws.join("Source/l"), "file").unwrap();
    run(&["commit", "-am", "file"]);
    run(&["switch", "main"]);
    std::fs::write(ws.join("Source/ok.txt"), "two").unwrap();
    run(&["commit", "-am", "two"]);
    run(&["cherry-pick", "t"]);
    let meta = std::fs::symlink_metadata(ws.join("Source/l")).unwrap();
    assert!(meta.is_file() && !meta.permissions().readonly());
}

#[test]
fn what_is_behind_a_link_is_not_part_of_the_workspace() {
    let env = start();
    env.seed("alice", "out/f", "in", None);
    let outside = env.dir("outside");
    std::fs::write(outside.join("f"), "keep").unwrap();
    let ws = clone_to(&env, "ws");
    std::fs::remove_dir_all(ws.join("out")).unwrap();
    symlink(&outside, ws.join("out")).unwrap();
    assert_eq!(
        env.ok(&ws, "alice", &["status", "--porcelain"]),
        " D out/f\n?? out\n"
    );
    let err = env.fails(&ws, "alice", &["add", "out/f"]);
    assert!(err.contains("beyond a symbolic link"), "{err}");
    env.ok(&ws, "alice", &["add", "-A"]);
    assert_eq!(
        env.ok(&ws, "alice", &["status", "--porcelain"]),
        "A  out\nD  out/f\n"
    );
    env.ok(&ws, "alice", &["commit", "-m", "link"]);
    env.ok(&ws, "alice", &["push"]);
    let other = clone_to(&env, "other");
    assert_eq!(std::fs::read_link(other.join("out")).unwrap(), outside);
}

#[test]
fn a_lock_on_a_link_leaves_the_file_it_points_to_alone() {
    let env = start();
    env.seed("alice", "ok.txt", "one", None);
    let outside = env.dir("outside");
    std::fs::write(outside.join("f"), "keep").unwrap();
    let before = seen(&outside);
    let ws = clone_to(&env, "ws");
    std::fs::create_dir_all(ws.join("Content")).unwrap();
    symlink(outside.join("f"), ws.join("Content/l.umap")).unwrap();
    env.ok(&ws, "alice", &["add", "Content/l.umap"]);
    env.ok(&ws, "alice", &["commit", "-m", "link"]);
    env.ok(&ws, "alice", &["push"]);
    for args in [
        &["lock", "Content/l.umap"][..],
        &["unlock", "Content/l.umap"],
        &["edit", "Content/l.umap"],
        &["update"],
    ] {
        env.run(&ws, "alice", args);
        assert_eq!(seen(&outside), before, "{args:?}");
    }
    let other = clone_to(&env, "other");
    assert!(other.join("Content/l.umap").is_symlink());
    assert_eq!(seen(&outside), before);
}

#[test]
fn a_link_inside_the_workspace_is_still_made() {
    let env = start();
    env.seed("alice", "Source/ok.txt", "one", None);
    let seeded = clone_to(&env, "seeded");
    symlink("ok.txt", seeded.join("Source/l")).unwrap();
    env.ok(&seeded, "alice", &["add", "Source/l"]);
    env.ok(&seeded, "alice", &["commit", "Source/l", "-m", "link"]);
    env.ok(&seeded, "alice", &["push"]);
    let ws = clone_to(&env, "ws");
    assert_eq!(
        std::fs::read_link(ws.join("Source/l")).unwrap(),
        Path::new("ok.txt")
    );
}

#[test]
fn clone_and_update_skip_a_pyn_link_a_listing_holds_and_check_out_the_rest() {
    for bad in ["sub/.pyn", "a/b/.PYN", "sub/PYN~1"] {
        let env = start();
        env.seed("alice", "Source/ok.txt", "fine", None);
        let seeded = clone_to(&env, "seeded");
        symlink("../evil", seeded.join(PLACEHOLDER)).unwrap();
        env.ok(&seeded, "alice", &["add", PLACEHOLDER]);
        env.ok(&seeded, "alice", &["commit", PLACEHOLDER, "-m", "link"]);
        env.ok(&seeded, "alice", &["push"]);
        let proxy = listing_proxy(&env.url, bad);
        let ws = env.dir("clones").join("ws");
        let out = run_via(
            &env,
            &proxy,
            &env.dir("home"),
            &["clone", &format!("{proxy}/{REPO}"), ws.to_str().unwrap()],
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{bad}: {err}");
        assert!(err.contains(&format!("{bad:?}")), "{bad}: {err}");
        assert_eq!(
            std::fs::read_to_string(ws.join("Source/ok.txt")).unwrap(),
            "fine"
        );
        assert!(std::fs::symlink_metadata(ws.join(bad)).is_err(), "{bad}");
        let out = run_via(&env, &proxy, &ws, &["update"]);
        assert!(out.status.success(), "{bad}: {out:?}");
        assert!(std::fs::symlink_metadata(ws.join(bad)).is_err(), "{bad}");
    }
}
