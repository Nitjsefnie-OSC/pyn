//! A server that cannot be reached is named, with the setting it came from; `login` in a workspace uses its server.

use crate::common;

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

const DEAD: &str = "http://127.0.0.1:1";
const GONE: &str = "https://pyn-test.invalid";

/// Runs `pyn` with only the variables given and `input` on standard input.
fn pyn(cwd: &Path, vars: &[(&str, &str)], args: &[&str], input: &str) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_pyn"));
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .env("HOME", cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Winsock fails to start without it.
    if let Some(root) = std::env::var_os("SYSTEMROOT") {
        cmd.env("SYSTEMROOT", root);
    }
    cmd.envs(vars.iter().copied());
    let mut child = cmd.spawn().unwrap();
    // A command that fails before reading its input may have closed the pipe.
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    child.wait_with_output().unwrap()
}

fn config(file: &Path, server: &str) {
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, format!("server = \"{server}\"\n")).unwrap();
}

/// The exit code of a failure and every stable fact in the error.
fn refused(out: &Output, facts: &[&str]) {
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(128), "{err}");
    for fact in facts {
        assert!(err.contains(fact), "no {fact:?} in {err}");
    }
}

#[test]
fn the_server_tried_and_where_it_was_set_are_named() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let user = dir.join("user.toml");
    config(&user, GONE);
    let base = [
        ("PYN_CLI_CONFIG", user.to_str().unwrap()),
        ("PYN_CONFIG_DIR", dir.to_str().unwrap()),
    ];
    let with_env = [base[0], base[1], ("PYN_SERVER", DEAD)];
    let list = ["repo", "list"];
    let login = ["login", "alice", "--password-stdin"];

    refused(&pyn(dir, &base, &list, ""), &[GONE, "--global server"]);
    refused(
        &pyn(dir, &base, &login, "secret\n"),
        &[GONE, "--global server"],
    );
    refused(
        &pyn(dir, &base, &["clone", "alice/game"], ""),
        &[GONE, "--global server"],
    );
    refused(&pyn(dir, &with_env, &list, ""), &[DEAD, "PYN_SERVER"]);
    refused(
        &pyn(dir, &with_env, &["--server", GONE, "repo", "list"], ""),
        &[GONE, "--server"],
    );
    // An http address that gives no answer is tried as a git remote.
    let source = format!("{DEAD}/alice/game");
    refused(&pyn(dir, &base, &["clone", &source], ""), &[DEAD]);
    let no_scheme = [base[0], base[1], ("PYN_SERVER", "127.0.0.1:1")];
    refused(
        &pyn(dir, &no_scheme, &list, ""),
        &["127.0.0.1:1", "PYN_SERVER"],
    );

    let ws = dir.join("ws");
    config(&ws.join(".pyn/local_only/config.toml"), DEAD);
    assert!(pyn(&ws, &base, &["config", "trust"], "").status.success());
    let out = pyn(&ws, &base, &list, "");
    refused(&out, &[DEAD, "`pyn config set server <url>`"]);
}

#[test]
fn login_inside_a_clone_signs_in_to_its_server() {
    let env = common::start_with_repo_and_accounts(&["alice"]);
    let parent = env.dir("work");
    env.ok(
        &parent,
        "alice",
        &["clone", &env.source(common::REPO), "ws"],
    );
    let inside = parent.join("ws/Content");
    std::fs::create_dir_all(&inside).unwrap();

    let tmp = tempfile::tempdir().unwrap();
    let user = tmp.path().join("user.toml");
    config(&user, DEAD);
    let vars = [
        ("PYN_CLI_CONFIG", user.to_str().unwrap()),
        ("PYN_CONFIG_DIR", tmp.path().to_str().unwrap()),
    ];
    assert!(
        pyn(&inside, &vars, &["config", "trust"], "")
            .status
            .success()
    );
    let out = pyn(
        &inside,
        &vars,
        &["login", "alice", "--password-stdin"],
        "correct horse battery\n",
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains(&env.url), "{text}");
    let who = pyn(&inside, &vars, &["whoami"], "");
    assert!(
        who.status.success(),
        "{}",
        String::from_utf8_lossy(&who.stderr)
    );
    assert!(String::from_utf8_lossy(&who.stdout).contains("alice"));
}
