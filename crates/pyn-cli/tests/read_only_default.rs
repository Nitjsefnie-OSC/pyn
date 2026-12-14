//! The read-only default for exclusive files as a repository and organization setting (decision #1062): the policy
//! file wins, then the organization, then on.

#![cfg(unix)]

use crate::common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use common::{Env, REPO, start, start_with_accounts};

const MAP: &str = "Content/m.umap";
const OFF: &str = "[meta]\ndefault = \"shared\"\nexclusive_read_only = false\n[exclusive]\npaths = [\"Content/\"]\n";
const PLAIN: &str = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\"]\n";

fn writable(ws: &Path, path: &str) -> bool {
    std::fs::metadata(ws.join(path))
        .unwrap()
        .permissions()
        .mode()
        & 0o222
        != 0
}

fn clone(env: &Env, repo: &str, name: &str) -> PathBuf {
    let ws = env.dir(name);
    let source = env.source(repo);
    env.ok(
        &env.dir("home"),
        "alice",
        &["clone", source.as_str(), ws.to_str().unwrap()],
    );
    pyn_git::canonicalize(&ws).unwrap()
}

fn commit_file(env: &Env, ws: &Path, path: &str, text: &str) {
    let file = ws.join(path);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    if file.exists() {
        common::make_writable(&file);
    }
    std::fs::write(&file, text).unwrap();
    env.ok(ws, "alice", &["add", path]);
    env.ok(ws, "alice", &["commit", "-m", "m"]);
    env.ok(ws, "alice", &["push"]);
}

#[test]
fn a_repository_whose_policy_turns_the_default_off_keeps_exclusive_files_writable() {
    let env = start();
    env.seed("alice", ".pyn/pyn.toml", OFF, None);
    env.seed("alice", MAP, "map one", None);
    let ws = clone(&env, REPO, "ws");
    assert!(writable(&ws, MAP), "the policy file turned the default off");
    let json = env.ok(&ws, "alice", &["--json", "status"]);
    assert!(
        json.contains("\"exclusive_read_only\": false")
            || json.contains("\"exclusive_read_only\":false"),
        "{json}"
    );
}

#[test]
fn a_repository_without_the_setting_keeps_exclusive_files_read_only() {
    let env = start();
    env.seed("alice", ".pyn/pyn.toml", PLAIN, None);
    env.seed("alice", MAP, "map one", None);
    let ws = clone(&env, REPO, "ws");
    assert!(!writable(&ws, MAP));
}

#[test]
fn the_organization_setting_applies_where_the_policy_file_is_silent() {
    let env = start_with_accounts(&["alice"]);
    let home = env.dir("home");
    env.ok(&home, "alice", &["org", "create", "acme"]);
    env.ok(
        &home,
        "alice",
        &["repo", "create", "acme/game", "--no-policy"],
    );
    let ws = clone(&env, "acme/game", "ws");
    commit_file(&env, &ws, ".pyn/pyn.toml", PLAIN);
    env.ok(&ws, "alice", &["lock", MAP]);
    commit_file(&env, &ws, MAP, "map one");
    env.ok(&ws, "alice", &["update"]);
    assert!(!writable(&ws, MAP), "on by default");

    let shown = env.ok(&home, "alice", &["org", "settings", "show", "acme"]);
    assert!(shown.contains("unset (on)"), "{shown}");
    let set = env.ok(
        &home,
        "alice",
        &[
            "org",
            "settings",
            "set",
            "acme",
            "--exclusive-read-only",
            "off",
        ],
    );
    assert!(set.contains("off"), "{set}");
    env.ok(&ws, "alice", &["update"]);
    assert!(writable(&ws, MAP), "the organization turned it off");

    env.ok(
        &home,
        "alice",
        &[
            "org",
            "settings",
            "set",
            "acme",
            "--exclusive-read-only",
            "on",
        ],
    );
    env.ok(&ws, "alice", &["update"]);
    assert!(!writable(&ws, MAP), "and back on");

    env.ok(
        &home,
        "alice",
        &[
            "org",
            "settings",
            "set",
            "acme",
            "--exclusive-read-only",
            "off",
        ],
    );
    let fresh = clone(&env, "acme/game", "fresh");
    assert!(writable(&fresh, MAP), "a new clone follows the setting");

    env.ok(
        &home,
        "alice",
        &[
            "org",
            "settings",
            "set",
            "acme",
            "--exclusive-read-only",
            "unset",
        ],
    );
    let shown = env.ok(&home, "alice", &["org", "settings", "show", "acme"]);
    assert!(shown.contains("unset (on)"), "{shown}");
}

#[test]
fn only_organization_owners_read_or_change_the_settings() {
    let env = start_with_accounts(&["alice", "bob"]);
    let home = env.dir("home");
    env.ok(&home, "alice", &["org", "create", "acme"]);
    env.join_org(&home, "alice", "acme", "bob");
    env.fails(&home, "bob", &["org", "settings", "show", "acme"]);
    env.fails(
        &home,
        "bob",
        &[
            "org",
            "settings",
            "set",
            "acme",
            "--exclusive-read-only",
            "off",
        ],
    );
}

#[test]
fn a_setting_that_is_not_named_keeps_its_value() {
    let env = start_with_accounts(&["alice"]);
    let home = env.dir("home");
    env.ok(&home, "alice", &["org", "create", "acme"]);
    let set = |args: &[&str]| {
        let mut all = vec!["org", "settings", "set", "acme"];
        all.extend_from_slice(args);
        env.ok(&home, "alice", &all);
        let shown = env.ok(&home, "alice", &["org", "settings", "show", "acme"]);
        let value = |label: &str| {
            let line = shown.lines().find(|l| l.contains(label)).unwrap();
            line.split(label).nth(1).unwrap().trim().to_string()
        };
        [
            value("exclusive files read-only until locked"),
            value("base role of new repositories"),
            value("agent tokens"),
        ]
    };
    assert_eq!(
        set(&["--exclusive-read-only", "off", "--base-role", "writer"]),
        ["off", "writer", "on"]
    );
    assert_eq!(set(&["--agent-tokens", "off"]), ["off", "writer", "off"]);
    assert_eq!(set(&["--base-role", "reader"]), ["off", "reader", "off"]);
    assert_eq!(
        set(&["--exclusive-read-only", "on"]),
        ["on", "reader", "off"]
    );
    assert_eq!(set(&[]), ["on", "reader", "off"]);
    assert_eq!(set(&["--base-role", "none"]), ["on", "none", "off"]);
    assert_eq!(
        set(&["--exclusive-read-only", "unset"]),
        ["unset (on)", "none", "off"]
    );
}

/// Answers every request with the same settings and records each request line and body.
fn answering_server() -> (String, std::sync::mpsc::Receiver<(String, String)>) {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap_or(0);
            let mut length = 0;
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).unwrap_or(0) == 0 || header.trim().is_empty() {
                    break;
                }
                if let Some(v) = header.to_lowercase().strip_prefix("content-length:") {
                    length = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0; length];
            let _ = reader.read_exact(&mut body);
            let _ = tx.send((
                line.trim().to_string(),
                String::from_utf8_lossy(&body).into(),
            ));
            let json = r#"{"exclusive_read_only":false,"base_role":"writer","agent_tokens":true}"#;
            let reply = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{json}",
                json.len()
            );
            let _ = reader.get_mut().write_all(reply.as_bytes());
        }
    });
    (url, rx)
}

#[test]
fn naming_every_setting_reads_none_of_them_first() {
    let (url, requests) = answering_server();
    let tmp = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_pyn"))
            .args(["org", "settings", "set", "acme"])
            .args(args)
            .current_dir(tmp.path())
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", tmp.path())
            .env("PYN_CONFIG_DIR", tmp.path().join("cfg"))
            .env("PYN_SERVER", &url)
            .env("PYN_TOKEN", "t")
            .output()
            .unwrap()
    };
    let all = run(&[
        "--base-role",
        "writer",
        "--exclusive-read-only",
        "off",
        "--agent-tokens",
        "on",
    ]);
    assert!(
        all.status.success(),
        "{}",
        String::from_utf8_lossy(&all.stderr)
    );
    let seen: Vec<_> = requests.try_iter().collect();
    let settings: Vec<_> = seen
        .iter()
        .filter(|(l, _)| l.contains("/settings"))
        .collect();
    assert_eq!(settings.len(), 1, "{seen:?}");
    assert!(settings[0].0.starts_with("PUT "), "{seen:?}");
    let sent: serde_json::Value = serde_json::from_str(&settings[0].1).unwrap();
    assert_eq!(
        sent,
        serde_json::json!({"exclusive_read_only": false, "base_role": "writer", "agent_tokens": true})
    );

    run(&["--base-role", "reader"]);
    let seen: Vec<_> = requests.try_iter().collect();
    assert!(
        seen.iter()
            .any(|(l, _)| l.starts_with("GET ") && l.contains("/settings")),
        "{seen:?}"
    );
}
