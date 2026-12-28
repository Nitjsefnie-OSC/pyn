//! `pyn doctor`: each broken setup is reported with its fix, nothing is changed and no secret is printed.

use crate::common;

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::Arc;

use common::{Env, start_uninitialised, start_with_clock};
use pyn_core::ManualClock;
use serde_json::{Value, json};

const PASSWORD: &str = "correct horse battery";
const SETUP: &str = "setup-token-0123456789";

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn report(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("not JSON ({e}): {}", text(out)))
}

fn check<'a>(report: &'a Value, id: &str) -> &'a Value {
    report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == id)
        .unwrap_or_else(|| panic!("no check {id} in {report}"))
}

fn status<'a>(report: &'a Value, id: &str) -> &'a str {
    check(report, id)["status"].as_str().unwrap()
}

/// Runs `pyn doctor` in text and `--json` form with the same credential and asserts neither prints any of `secrets`.
fn doctor(run: impl Fn(&[&str]) -> Output, args: &[&str], code: i32, secrets: &[&str]) -> Value {
    let json = [args, &["doctor", "--json"]].concat();
    let plain = [args, &["doctor"]].concat();
    let (json, plain) = (run(&json), run(&plain));
    for out in [&json, &plain] {
        assert_eq!(out.status.code(), Some(code), "{}", text(out));
        for secret in secrets {
            assert!(!text(out).contains(secret), "{}", text(out));
        }
    }
    report(&json)
}

/// Runs `pyn` with no server named by the environment, so the folder's or the user's settings decide.
fn without_server(env: &Env, cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_pyn"))
        .args(args)
        .current_dir(cwd)
        .env("PYN_CONFIG_DIR", env.config_dir())
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Author")
        .env("GIT_AUTHOR_EMAIL", "author@example.com")
        .env("GIT_COMMITTER_NAME", "Author")
        .env("GIT_COMMITTER_EMAIL", "author@example.com")
        .env_remove("PYN_CLI_CONFIG")
        .env_remove("PYN_SERVER")
        .env_remove("PYN_TOKEN")
        .env_remove("PYN_USER")
        .env_remove("PYN_REPO")
        .env_remove("PYN_DIR")
        .output()
        .unwrap()
}

fn saved_token(env: &Env) -> String {
    let file = std::fs::read_to_string(env.config_dir().join("credentials.toml")).unwrap();
    let line = file.lines().find(|l| l.starts_with("token = ")).unwrap();
    line.split('"').nth(1).unwrap().to_string()
}

#[test]
fn a_sign_in_is_reported_with_its_expiry_and_a_refused_token_with_the_fix() {
    let env = start_uninitialised(SETUP);
    let home = env.dir("home");
    let password = format!("{PASSWORD}\n");
    let setup = ["setup", "root", "--setup-token", SETUP, "--password-stdin"];
    let out = env.run_stdin(&home, "-", &setup, &password);
    assert!(out.status.success(), "{}", text(&out));
    let out = env.run_stdin(
        &home,
        "-",
        &["login", "root", "--password-stdin"],
        &password,
    );
    assert!(out.status.success(), "{}", text(&out));
    let token = saved_token(&env);
    let secret = token.rsplit('_').next().unwrap();

    let ok = doctor(|a| env.run(&home, "-", a), &[], 0, &[&token, secret]);
    assert_eq!(ok["ok"], true);
    assert_eq!(status(&ok, "sign_in"), "ok");
    assert_eq!(ok["account"]["user"], "root");
    assert!(ok["account"]["expires_at"].is_string(), "{ok}");
    assert_eq!(ok["server"]["version"], env!("CARGO_PKG_VERSION"));

    let wrong = "pyn_nothing_wrongsecretvalue";
    let refused = doctor(
        |a| env.run_with_token(&home, wrong, a),
        &[],
        1,
        &[wrong, "wrongsecretvalue"],
    );
    assert_eq!(status(&refused, "sign_in"), "problem");
    assert!(check(&refused, "sign_in")["fix"].is_string());
    assert_eq!(status(&refused, "locks"), "skipped");
}

#[test]
fn an_unreachable_server_is_reported_without_the_secrets_of_the_run() {
    let env = common::start();
    let home = env.dir("home");
    let token = "pyn_id_unreachablesecret";
    let server = "https://someone:hunterpassword@127.0.0.1:1";
    let out = doctor(
        |a| env.run_with_token(&home, token, a),
        &["--server", server],
        1,
        &[token, "unreachablesecret", "hunterpassword", "someone"],
    );
    assert_eq!(status(&out, "server"), "problem");
    assert_eq!(status(&out, "sign_in"), "skipped");
    assert_eq!(out["server"]["url"], "(not shown)");
}

fn configure(ws: &Path, config: &str) {
    let local = ws.join(".pyn/local_only");
    std::fs::create_dir_all(&local).unwrap();
    std::fs::write(local.join("config.toml"), config).unwrap();
}

#[test]
fn a_server_only_the_folder_names_is_reported_and_never_contacted() {
    let env = common::start();
    let ws = env.dir("ws");
    let config = format!("server = \"{}\"\nrepo = \"alice/game\"\n", env.url);
    configure(&ws, &config);
    env.take_requests();
    let run = |a: &[&str]| without_server(&env, &ws, a);
    let out = doctor(run, &[], 1, &[]);
    assert_eq!(status(&out, "server"), "problem");
    assert!(
        check(&out, "server")["fix"]
            .as_str()
            .unwrap()
            .contains("pyn config trust")
    );
    assert_eq!(env.take_requests(), Vec::<String>::new());
    assert_eq!(
        std::fs::read_to_string(ws.join(".pyn/local_only/config.toml")).unwrap(),
        config
    );
}

#[test]
fn unreadable_workspace_files_are_named_without_being_quoted() {
    let env = common::start();
    let ws = env.dir("ws");
    configure(&ws, "token = \"pyn_id_inthefile\"\n");
    let out = doctor(|a| env.run(&ws, "alice", a), &[], 1, &["inthefile"]);
    assert_eq!(status(&out, "workspace"), "problem");

    configure(&ws, "repo = \"alice/game\"\n");
    let state = ws.join(".pyn/local_only/state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("files.toml"), "pyn_id_inthestate").unwrap();
    let out = doctor(|a| env.run(&ws, "alice", a), &[], 1, &["inthestate"]);
    assert_eq!(status(&out, "workspace"), "problem");
    assert_eq!(status(&out, "repository"), "ok");
    assert_eq!(status(&out, "policy"), "ok");
}

#[test]
fn a_lock_about_to_run_out_is_a_warning_that_names_it() {
    // The server's clock is behind, so an 8 hour lease it grants ends a few minutes from the real now.
    let behind = chrono::Utc::now() - chrono::Duration::hours(8) + chrono::Duration::minutes(10);
    let env = start_with_clock(Arc::new(ManualClock::new(behind)));
    let home = env.dir("home");
    env.ok(&home, "alice", &["lock", "Content/m.umap"]);
    let out = doctor(|a| env.run(&home, "alice", a), &[], 0, &[]);
    assert_eq!(status(&out, "locks"), "warning");
    let message = check(&out, "locks")["message"].as_str().unwrap();
    assert!(message.contains("Content/m.umap"), "{message}");
}

#[test]
fn a_repository_with_no_server_and_one_the_account_cannot_see() {
    let env = common::start();
    let ws = env.dir("alone");
    let run = |a: &[&str]| without_server(&env, &ws, a);
    let out = run(&["init"]);
    assert!(out.status.success(), "{}", text(&out));
    let out = doctor(run, &[], 0, &[]);
    assert_eq!(status(&out, "workspace"), "ok");
    assert_eq!(status(&out, "server"), "skipped");

    let home = env.dir("home");
    let out = doctor(
        |a| env.run(&home, "alice", a),
        &["--repo", "alice/nothing"],
        1,
        &[],
    );
    assert_eq!(status(&out, "repository"), "problem");
}

#[test]
fn a_password_in_an_address_or_a_repository_name_is_never_printed() {
    let env = common::start();
    let home = env.dir("home");
    for (server, shown) in [
        ("someone:hunterpassword@127.0.0.1:1", "(not shown)"),
        (
            "https://someone:4455/hunterpassword@127.0.0.1:1",
            "https://someone:4455",
        ),
        ("u:hunterpassword://x@127.0.0.1:1", "(not shown)"),
        ("http://u:hunterpassword", "(not shown)"),
        ("http://:hunterpassword@127.0.0.1:1", "(not shown)"),
        ("https://127.0.0.1:1#hunterpassword", "(not shown)"),
        ("https://127.0.0.1:1?a=b@hunterpassword", "(not shown)"),
    ] {
        let out = doctor(
            |a| env.run(&home, "alice", a),
            &["--server", server],
            1,
            &["hunterpassword"],
        );
        assert_eq!(out["server"]["url"], shown, "{server}");
        assert_eq!(status(&out, "server"), "problem", "{server}");
    }
    for repo in ["u:hunterpassword@h/a/b", "u:hunterpassword@h/a"] {
        let out = doctor(
            |a| env.run(&home, "alice", a),
            &["--repo", repo],
            1,
            &["hunterpassword"],
        );
        assert_eq!(status(&out, "repository"), "problem", "{repo}");
    }
}

#[test]
fn unreadable_user_settings_never_send_the_token_to_the_default_server() {
    let env = common::start();
    let home = env.dir("home");
    std::fs::write(env.config_dir().join("config.toml"), "not = [toml").unwrap();
    let run = |a: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_pyn"))
            .args(a)
            .current_dir(&home)
            .env("PYN_CONFIG_DIR", env.config_dir())
            .env("PYN_TOKEN", "pyn_id_unsentsecret")
            .env_remove("PYN_CLI_CONFIG")
            .env_remove("PYN_SERVER")
            .env_remove("PYN_REPO")
            .env_remove("PYN_DIR")
            .output()
            .unwrap()
    };
    let out = doctor(run, &[], 1, &["unsentsecret"]);
    assert_eq!(status(&out, "settings"), "problem");
    assert_eq!(status(&out, "server"), "skipped");
    assert!(out["server"].is_null(), "{out}");
}

/// Every file below `dir` with its content.
fn snapshot(dir: &Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.push((path.clone(), Vec::new()));
            found.extend(snapshot(&path));
        } else {
            found.push((path.clone(), std::fs::read(&path).unwrap()));
        }
    }
    found.sort();
    found
}

#[test]
fn a_local_store_is_checked_without_being_repaired_and_its_settings_are_listed() {
    let env = common::start();
    let ws = env.dir("alone");
    let run = |a: &[&str]| without_server(&env, &ws, a);
    std::fs::write(ws.join("a.txt"), "one\n").unwrap();
    for args in [
        &["init"][..],
        &["add", "a.txt"],
        &["commit", "-m", "one"],
        &["branch", "other"],
    ] {
        let out = run(args);
        assert!(out.status.success(), "{}", text(&out));
    }
    let store = ws.join(".pyn/local_only/store");
    let config = std::fs::read_to_string(store.join("config")).unwrap();
    let without: String = config
        .lines()
        .filter(|l| !l.trim_start().starts_with("upstreams"))
        .map(|l| format!("{l}\n"))
        .collect();
    assert_ne!(without, config);
    std::fs::write(store.join("config"), &without).unwrap();
    let before = snapshot(&ws);
    doctor(run, &[], 0, &[]);
    assert_eq!(snapshot(&ws), before);

    std::fs::write(store.join("config"), &config).unwrap();
    std::fs::write(store.join("HEAD"), "ref: refs/heads/other\n").unwrap();
    let before = snapshot(&ws);
    doctor(run, &[], 0, &[]);
    assert_eq!(snapshot(&ws), before);

    let planted = format!("{config}[core]\n\thooksPath = /nowhere\n");
    std::fs::write(store.join("config"), planted).unwrap();
    let out = doctor(run, &[], 0, &[]);
    assert_eq!(status(&out, "approvals"), "warning");
}

/// A server that answers every request with `body` and says the repository moved to `moved`.
fn echoing(moved: &str, body: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let reply = format!(
        "HTTP/1.1 200 OK\r\nx-pyn-moved-to: {moved}\r\ncontent-type: application/json\r\n\
         content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
            while lines.next().is_some_and(|l| l.is_ok_and(|l| !l.is_empty())) {}
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    url
}

#[test]
fn what_a_server_sends_can_neither_leak_the_token_nor_forge_a_line() {
    let env = common::start();
    let home = env.dir("home");
    let token = "pyn_id_echoedsecret";
    let body = r#"{"version":"9\nok       forged pyn_id_echoed\nsecret /hidden-path"}"#;
    let server = format!("{}/hidden-path", echoing(token, body));
    let run = |a: &[&str]| env.run_with_token(&home, token, a);
    let args = ["--server", server.as_str(), "doctor"];
    let out = run(&args);
    let shown = text(&out);
    assert!(!shown.contains("echoedsecret"), "{shown}");
    assert!(!shown.contains("hidden-path"), "{shown}");
    assert!(!shown.contains("echoed\nsecret"), "{shown}");
    assert!(
        !shown.lines().any(|l| l.starts_with("ok       forged")),
        "{shown}"
    );
}

/// An address that records whether anything reached it.
fn listening() -> (TcpListener, std::net::SocketAddr) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let at = listener.local_addr().unwrap();
    (listener, at)
}

#[test]
fn an_address_with_a_backslash_gets_no_token_and_is_not_printed() {
    let env = common::start();
    let home = env.dir("home");
    let (listener, at) = listening();
    let server = format!("http://{at}\\hunterpassword@127.0.0.1:1");
    let token = "pyn_id_backslashsecret";
    let out = doctor(
        |a| env.run_with_token(&home, token, a),
        &["--server", &server],
        1,
        &["backslashsecret", "hunterpassword"],
    );
    assert_eq!(out["server"]["url"], "(not shown)");
    assert!(listener.accept().is_err(), "a request was sent");
}

#[test]
fn a_linked_work_tree_cut_off_from_its_repository_sends_nothing() {
    let env = common::start();
    let main = env.dir("main");
    let run = |a: &[&str]| without_server(&env, &main, a);
    std::fs::write(main.join("a.txt"), "one\n").unwrap();
    for args in [
        &["init"][..],
        &["add", "a.txt"],
        &["commit", "-m", "one"],
        &["worktree", "add", "../linked"],
    ] {
        let out = run(args);
        assert!(out.status.success(), "{}", text(&out));
    }
    let linked = main.with_file_name("linked");
    std::fs::rename(&main, main.with_file_name("moved")).unwrap();
    let user = format!("server = \"{}\"\n", env.url);
    std::fs::write(env.config_dir().join("config.toml"), user).unwrap();
    env.take_requests();
    let run = |a: &[&str]| {
        let mut all = vec!["--token", "pyn_id_movedsecret"];
        all.extend(a);
        without_server(&env, &linked, &all)
    };
    let out = doctor(run, &[], 1, &["movedsecret"]);
    assert_eq!(status(&out, "workspace"), "problem");
    assert_eq!(status(&out, "approvals"), "skipped");
    assert_eq!(status(&out, "server"), "skipped");
    assert!(out["server"].is_null(), "{out}");
    assert_eq!(env.take_requests(), Vec::<String>::new());
}

#[test]
fn addresses_whoami_accepts_are_used_the_same_way() {
    let env = common::start();
    let home = env.dir("home");
    let at = env.url.strip_prefix("http://").unwrap().to_string();
    for server in [
        format!("http:{at}"),
        format!(" http://{at}"),
        format!("http://{at}/@team"),
    ] {
        let args = ["--server", server.as_str()];
        let whoami = env.run(&home, "alice", &[&args[..], &["whoami"]].concat());
        env.take_requests();
        let out = env.run(&home, "alice", &[&args[..], &["doctor", "--json"]].concat());
        assert!(!env.take_requests().is_empty(), "{server}");
        let out = report(&out);
        assert_eq!(out["server"]["url"], env.url.as_str(), "{server}");
        assert_eq!(
            status(&out, "sign_in") == "ok",
            whoami.status.success(),
            "{server}: {out}"
        );
    }
}

#[test]
fn with_no_server_set_and_no_settings_file_nothing_is_sent() {
    let env = common::start();
    let home = env.dir("home");
    let _ = std::fs::remove_file(env.config_dir().join("config.toml"));
    let run = |a: &[&str]| {
        let mut all = vec!["--token", "pyn_id_nowheresecret"];
        all.extend(a);
        without_server(&env, &home, &all)
    };
    let out = doctor(run, &[], 1, &["nowheresecret"]);
    assert_eq!(status(&out, "server"), "problem");
    assert!(check(&out, "server")["fix"].is_string());
    assert_eq!(status(&out, "sign_in"), "skipped");
    assert!(out["server"].is_null(), "{out}");
}

#[test]
fn a_named_repository_leaves_out_the_server_of_a_folder_with_none() {
    let env = common::start();
    let ws = env.dir("alone");
    let run = |a: &[&str]| without_server(&env, &ws, a);
    let out = run(&["init"]);
    assert!(out.status.success(), "{}", text(&out));
    let file = ws.join(".pyn/local_only/config.toml");
    let mine = std::fs::read_to_string(&file).unwrap_or_default();
    configure(&ws, &format!("{mine}server = \"http://127.0.0.1:1\"\n"));
    let user = format!("server = \"{}\"\n", env.url);
    std::fs::write(env.config_dir().join("config.toml"), user).unwrap();
    let args = ["--user", "alice", "--repo", "alice/nothing"];
    let out = doctor(run, &args, 1, &[]);
    assert_eq!(out["server"]["url"], env.url.as_str());
    assert_eq!(out["server"]["source"], "your user settings");
    assert_eq!(status(&out, "server"), "ok");
}

#[test]
fn an_address_or_path_that_is_also_a_word_leaves_other_text_alone() {
    let env = common::start();
    let home = env.dir("home");
    let run = |a: &[&str]| env.run(&home, "alice", a);
    let under = format!("{}/pyn", env.url);
    let args = ["--server", under.as_str(), "--repo", "alice/pyn"];
    let out = doctor(run, &args, 1, &[]);
    assert_eq!(out["repo"]["name"], "alice/pyn");

    let out = doctor(run, &["--server", "pyn"], 1, &[]);
    assert_eq!(out["server"]["url"], "(not shown)");
    let message = check(&out, "server")["message"].as_str().unwrap();
    assert!(message.contains("pyn can use"), "{message}");
}

#[test]
fn the_name_of_a_file_is_printed_whole_beside_an_address_with_a_path_like_it() {
    let env = common::start();
    let home = env.dir("home");
    // Answers every request of the command at once.
    let answer = json!({
        "version": env!("CARGO_PKG_VERSION"), "local_commits": true,
        "id": "1", "user_id": "1", "user": "alice", "permissions": ["read"], "can_delete": false,
        "default_mode": "shared", "rules": [], "source": "initial",
        "warning": ".pyn/pyn.toml is invalid: line 1",
        "locks": [{
            "owner": "alice", "name": "pyn", "path": "crates/pyn-cli/pyn/x",
            "acquired_at": "2026-01-01T00:00:00Z", "expires_at": "2026-01-01T08:00:00Z",
        }],
        "next_after": null,
    });
    let server = format!("{}/pyn", echoing("alice/pyn", &answer.to_string()));
    let args = ["--server", server.as_str(), "--repo", "alice/pyn"];
    let out = doctor(|a| env.run(&home, "alice", a), &args, 1, &[]);
    for (id, name) in [
        ("policy", ".pyn/pyn.toml is invalid"),
        ("locks", "crates/pyn-cli/pyn/x in alice/pyn"),
    ] {
        let message = check(&out, id)["message"].as_str().unwrap();
        assert!(message.contains(name), "{id}: {message}");
    }
}
