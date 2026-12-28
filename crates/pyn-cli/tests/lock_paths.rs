//! `pyn lock` with a path that names no file: a pattern, a typo or another case.

use std::path::Path;
use std::process::Output;

use crate::common::real::Server;

fn err(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn locks(server: &Server, ws: &Path) -> String {
    server.ok(ws, "alice", &["locks", "--json"])
}

#[test]
fn a_pattern_is_refused_and_a_path_of_no_file_warns() {
    let server = Server::with_game();
    let ws = server.dir("ws");
    server.ok(
        &server.dir("home"),
        "alice",
        &["clone", "alice/game", ws.to_str().unwrap()],
    );
    std::fs::create_dir_all(ws.join("Content")).unwrap();
    std::fs::write(ws.join("Content/hero.png"), "v1").unwrap();
    std::fs::write(ws.join("Content/[1].png"), "v1").unwrap();
    let lock = |path: &str| server.run_with(&ws, "alice", &["lock", path], None);

    for path in ["Content/hero.png", "Content/[1].png"] {
        let out = lock(path);
        assert!(out.status.success(), "{}", err(&out));
        assert!(!err(&out).contains("warning:"), "{path}: {}", err(&out));
    }
    server.ok(&ws, "alice", &["add", "Content"]);
    server.ok(&ws, "alice", &["commit", "-m", "art"]);
    server.ok(&ws, "alice", &["push"]);

    let out = lock("Content/*");
    assert!(!out.status.success());
    assert!(!locks(&server, &ws).contains("Content/*"));

    let out = lock("Content/nothere.png");
    assert!(out.status.success(), "{}", err(&out));
    assert!(err(&out).contains("warning:"), "{}", err(&out));

    let out = lock("Content/Hero.png");
    let said = err(&out);
    assert!(
        said.contains("warning:") && said.contains("Content/hero.png"),
        "{said}"
    );

    let out = server.run_with(&ws, "alice", &["lock", "--json", "Content/typo.png"], None);
    assert!(out.status.success(), "{}", err(&out));
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["lock"]["path"], "Content/typo.png");
    assert!(err(&out).contains("warning:"), "{}", err(&out));

    // A file only the branch has is found there, inside a workspace or not.
    let home = server.dir("elsewhere");
    let outside = |path: &str| {
        server.run_with(
            &home,
            "alice",
            &["lock", path, "--repo", "alice/game"],
            None,
        )
    };
    let out = outside("Content/hero.png");
    assert!(out.status.success(), "{}", err(&out));
    assert!(!err(&out).contains("warning:"), "{}", err(&out));
    assert!(!outside("Content/*.png").status.success());
    assert!(err(&outside("Content/gone.png")).contains("warning:"));
}

#[test]
fn only_the_repository_path_is_checked_for_pattern_characters() {
    let server = Server::with_game();
    let ws = server.dir("[proj]/ws");
    server.ok(
        &server.dir("home"),
        "alice",
        &["clone", "alice/game", ws.to_str().unwrap()],
    );
    let file = ws.join("Content/new.png");
    server.ok(&ws, "alice", &["lock", file.to_str().unwrap()]);
    let pattern = ws.join("Content/*.png");
    server.fails(&ws, "alice", &["lock", pattern.to_str().unwrap()]);
}

#[test]
fn one_command_lists_the_branch_once() {
    let server = Server::with_game_env(&[("PYN_LOG_FORMAT", "json")]);
    let home = server.dir("elsewhere");
    let listings = || {
        let log = server.log();
        log.lines().filter(|l| l.contains(r#"/files","#)).count()
    };
    let before = listings();
    let paths = ["Content/a.png", "Content/b.png", "Content/c.png"];
    let args = [&["lock", "--repo", "alice/game"][..], &paths].concat();
    server.ok(&home, "alice", &args);
    assert_eq!(listings() - before, 1);
}
