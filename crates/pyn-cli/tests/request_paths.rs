//! A name given on the command line addresses only the thing it names, whatever characters it holds.

use crate::common;

use common::{cell_rows, start_with_accounts};

#[test]
fn a_name_never_addresses_another_route() {
    let env = start_with_accounts(&["alice", "bob"]);
    let home = env.dir("home");
    let run = |args: &[&str]| env.ok(&home, "alice", args);
    run(&["org", "create", "acme"]);
    env.join_org(&home, "alice", "acme", "bob");
    run(&["repo", "create", "acme/game"]);
    run(&["team", "create", "acme", "art"]);
    let ws = env.dir("ws");
    let at = env.source("acme/game");
    run(&["clone", &at, ws.to_str().unwrap(), "--no-local-store"]);
    run(&["tag", "v1", "--repo", "acme/game"]);

    let on = ["--repo", "acme/game"];
    let hostile: [(&str, &[&str]); 16] = [
        ("user", &["member", "remove", "../../game", on[0], on[1]]),
        ("user", &["member", "remove", "..", on[0], on[1]]),
        (
            "user",
            &["member", "set", "../../game", "reader", on[0], on[1]],
        ),
        ("user", &["member", "set", "..", "reader", on[0], on[1]]),
        ("user", &["org", "member", "remove", "acme", "../../acme"]),
        ("user", &["org", "member", "remove", "acme", "."]),
        ("user", &["org", "member", "remove", "acme", "%2e%2e"]),
        ("organization", &["org", "delete", "../orgs/acme", "--yes"]),
        ("organization", &["org", "member", "remove", "..", "acme"]),
        ("team", &["team", "delete", "acme/..", "--yes"]),
        ("team", &["team", "revoke", "acme/..", "acme/game"]),
        ("repository", &["repo", "delete", "acme/..", "--yes"]),
        ("repository", &["repo", "delete", "../orgs", "--yes"]),
        ("repository", &["ls", "--repo", "../.."]),
        ("tag", &["tag", "-d", "../../game", on[0], on[1]]),
        ("tag", &["tag", "-d", "v1?x=1", on[0], on[1]]),
    ];
    for (kind, args) in hostile {
        env.take_requests();
        env.fails(&home, "alice", args);
        let sent = env.take_requests();
        for route in ["/v1/orgs/acme", "/v1/repos/acme/game"] {
            let hit = sent.iter().any(|r| r == &format!("DELETE {route}"));
            assert!(!hit, "{kind} {args:?} reached {route}: {sent:?}");
        }
    }
    for name in ["../../game", "..", "a/../../x"] {
        env.fails(&ws, "alice", &["branch", "-D", name]);
    }

    assert!(run(&["org", "list"]).contains("acme"));
    assert!(run(&["repo", "show", "acme/game"]).contains("acme/game"));
    assert_eq!(cell_rows(&run(&["org", "member", "list", "acme"])).len(), 3);
    assert!(run(&["team", "list", "acme"]).contains("art"));
    assert!(run(&["tag", "--repo", "acme/game"]).contains("v1"));
}

#[test]
fn unusual_names_reach_what_they_name() {
    let env = common::start();
    env.seed("alice", "Source/a.cpp", "a", None);
    let ws = env.dir("ws");
    let home = env.dir("home");
    let at = env.source("alice/game");
    let dir = ws.to_str().unwrap();
    env.ok(&home, "alice", &["clone", &at, dir, "--no-local-store"]);
    for branch in ["feature/a#b", "100%25", "é+x@y"] {
        env.ok(&ws, "alice", &["branch", branch]);
        env.ok(&ws, "alice", &["branch", "-D", branch]);
        assert!(!env.ok(&ws, "alice", &["branch"]).contains(branch));
        env.ok(&ws, "alice", &["tag", branch]);
        env.ok(&ws, "alice", &["tag", "-d", branch]);
        assert!(!env.ok(&ws, "alice", &["tag"]).contains(branch));
    }
    let path = "Content/../x";
    env.fails(&ws, "alice", &["lock", path]);
    let path = "Content/a#b%2e%2e&c.umap";
    env.ok(&ws, "alice", &["lock", path]);
    assert!(env.ok(&ws, "alice", &["locks"]).contains(path));
    env.ok(&ws, "alice", &["unlock", path]);
}

#[test]
fn an_address_may_spell_a_space_encoded() {
    let env = start_with_accounts(&["alice", "bob"]);
    let home = env.dir("home");
    env.ok(&home, "alice", &["org", "create", "Test Studio"]);
    env.ok(&home, "alice", &["repo", "create", "test-studio/my-game"]);
    env.ok(&home, "alice", &["team", "create", "test-studio", "art"]);
    let typed = "Test%20Studio/my%20game";
    for args in [
        &["repo", "show", typed][..],
        &["ls", "--repo", typed],
        &["org", "show", "Test%20Studio"],
        &["team", "list", "Test%20Studio"],
        &["team", "show", "Test%20Studio/art"],
        &["repo", "show", "Test Studio/my game"],
    ] {
        env.ok(&home, "alice", args);
    }
    for (dir, source) in [("short", typed.to_string()), ("full", env.source(typed))] {
        let ws = env.dir(dir);
        env.ok(&home, "alice", &["clone", &source, ws.to_str().unwrap()]);
        let config = std::fs::read_to_string(ws.join(".pyn/local_only/config.toml")).unwrap();
        assert!(config.contains(typed), "the workspace keeps it: {config}");
        env.ok(&ws, "alice", &["fetch"]);
        env.ok(&ws, "alice", &["locks"]);
        env.ok(&ws, "alice", &["member", "list"]);
    }
}
