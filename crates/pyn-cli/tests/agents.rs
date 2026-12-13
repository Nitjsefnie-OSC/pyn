//! Agent tokens on the command line: creating them, their own locks, and the refusals that name who holds a path.

#![cfg(unix)]

use crate::common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use common::{Env, REPO, cell_rows, start};

const MAP: &str = "Content/m.umap";

fn agent(env: &Env, home: &Path, name: &str, extra: &[&str]) -> String {
    let mut args = vec!["token", "create", name, "--agent", "--repos", REPO];
    args.extend(extra);
    env.ok(home, "alice", &args).trim().to_string()
}

fn as_agent(env: &Env, token: &str, args: &[&str]) -> std::process::Output {
    let mut all = vec!["--repo", REPO];
    all.extend(args);
    env.run_with_token(&env.dir("home"), token, &all)
}

fn text(out: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn json(out: &std::process::Output) -> serde_json::Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{}", text(out)))
}

#[test]
fn an_agent_is_read_only_unless_told_and_is_listed_as_one() {
    let env = start();
    env.seed("alice", MAP, "map one", None);
    let home = env.dir("home");
    let reader = agent(&env, &home, "reader", &[]);
    let row = cell_rows(&env.ok(&home, "alice", &["token", "list"]))
        .into_iter()
        .find(|r| r.iter().any(|c| c == "reader"))
        .unwrap();
    assert_eq!(row[2], "agent");
    assert!(row.last().unwrap().contains("contents:read"), "{row:?}");

    let who = text(&as_agent(&env, &reader, &["whoami"]));
    assert!(who.contains("agent reader (read only)"), "{who}");
    assert!(who.contains(REPO), "{who}");

    let out = as_agent(&env, &reader, &["lock", MAP, "--json"]);
    assert!(!out.status.success());
    assert_eq!(json(&out)["error"]["code"], "agent_read_only");
    assert!(!text(&as_agent(&env, &reader, &["locks"])).contains(MAP));
}

#[test]
fn an_agent_cannot_make_agents_and_a_person_may_span_owners() {
    let env = start();
    let home = env.dir("home");
    let one = agent(&env, &home, "agent-1", &["--read-write"]);
    let out = as_agent(&env, &one, &["token", "create", "kid", "--agent"]);
    assert!(!out.status.success());
    assert!(
        text(&out).contains("an agent cannot make agents"),
        "{}",
        text(&out)
    );
    assert!(text(&out).contains("--read-write"), "{}", text(&out));
    let made = env.run(
        &home,
        "alice",
        &[
            "token",
            "create",
            "wide",
            "--agent",
            "--repos",
            REPO,
            "--repos",
            "studio/tools",
        ],
    );
    assert!(!text(&made).contains("one owner"), "{}", text(&made));
}

#[test]
fn options_that_exclude_each_other_are_a_usage_error() {
    let env = start();
    let home = env.dir("home");
    for extra in [
        &["--read-write", "--full-access"][..],
        &["--read-write", "--permissions", "contents:read"],
        &["--all-repos"],
    ] {
        let mut args = vec!["token", "create", "x", "--agent", "--repos", REPO];
        args.extend(extra);
        let out = env.run(&home, "alice", &args);
        assert_eq!(out.status.code(), Some(129), "{args:?}: {}", text(&out));
    }
    let out = env.run(
        &home,
        "alice",
        &[
            "token",
            "create",
            "y",
            "--agent",
            "--all-repos",
            "--full-access",
        ],
    );
    assert!(!out.status.success());
    assert!(text(&out).contains("--yes"), "{}", text(&out));
    assert!(text(&out).contains("never"), "{}", text(&out));
    assert!(String::from_utf8_lossy(&out.stdout).trim().is_empty());
    let made = env.ok(
        &home,
        "alice",
        &[
            "token",
            "create",
            "y",
            "--agent",
            "--all-repos",
            "--full-access",
            "--yes",
        ],
    );
    assert_eq!(made.trim().lines().count(), 1, "{made}");
}

#[test]
fn agents_hold_locks_of_their_own_and_the_person_may_take_them_over() {
    let env = start();
    env.seed("alice", MAP, "map one", None);
    let home = env.dir("home");
    let one = agent(&env, &home, "agent-1", &["--read-write"]);
    let two = agent(&env, &home, "agent-2", &["--read-write"]);
    env.ok(&home, "bob", &["--repo", REPO, "locks"]);

    let out = as_agent(&env, &one, &["lock", MAP]);
    assert!(out.status.success(), "{}", text(&out));

    let listed = env.ok(&home, "alice", &["locks"]);
    assert!(listed.contains("you (agent-1)"), "{listed}");
    let mine = cell_rows(&env.ok(&home, "alice", &["locks", "--mine"]));
    assert_eq!(mine[1][3], "agent-1", "{mine:?}");
    let others = env.ok(&home, "bob", &["locks"]);
    assert!(
        !others.contains("agent-1") && others.contains("alice"),
        "{others}"
    );

    let seen = text(&as_agent(&env, &two, &["locks"]));
    assert!(
        seen.contains("agent-1") && !seen.contains("you (agent-1)"),
        "{seen}"
    );
    let refused = text(&as_agent(&env, &two, &["lock", MAP]));
    assert!(refused.contains("locked by agent-1"), "{refused}");
    assert!(!refused.contains("--take-over"), "{refused}");
    let refused = env.fails(&home, "alice", &["lock", MAP]);
    assert!(
        refused.contains("locked by your agent agent-1"),
        "{refused}"
    );
    assert!(
        refused.contains("pyn unlock") && refused.contains("--take-over"),
        "{refused}"
    );

    let out = as_agent(&env, &two, &["lock", "--take-over", MAP]);
    assert!(!out.status.success());
    let out = env.run(&home, "bob", &["lock", "--take-over", MAP]);
    assert!(!out.status.success());

    env.ok(&home, "alice", &["lock", "--take-over", MAP]);
    let listed = env.ok(&home, "alice", &["locks"]);
    assert!(!listed.contains("agent-1"), "{listed}");
    env.ok(&home, "alice", &["unlock", MAP]);

    as_agent(&env, &two, &["lock", MAP]);
    env.ok(&home, "alice", &["unlock", MAP]);
    assert!(env.ok(&home, "alice", &["locks"]).contains("no locks"));
}

fn clone(env: &Env) -> PathBuf {
    let ws = env.dir("ws");
    let source = env.source(REPO);
    env.ok(
        &env.dir("home"),
        "alice",
        &["clone", "--local-store", &source, ws.to_str().unwrap()],
    );
    pyn_git::canonicalize(&ws).unwrap()
}

fn writable(ws: &Path) -> bool {
    std::fs::metadata(ws.join(MAP))
        .unwrap()
        .permissions()
        .mode()
        & 0o222
        != 0
}

#[test]
fn edit_names_the_holder_and_asks_before_making_the_file_writable() {
    let env = start();
    env.seed("alice", MAP, "map one", None);
    let ws = clone(&env);
    let home = env.dir("home");

    let out = env.run(&ws, "alice", &["edit", MAP]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("is writable") && !text(&out).contains("locked by"));
    let mode = std::fs::metadata(ws.join(MAP)).unwrap().permissions();
    std::fs::set_permissions(
        ws.join(MAP),
        std::fs::Permissions::from_mode(mode.mode() & !0o222),
    )
    .unwrap();

    env.ok(&home, "bob", &["--repo", REPO, "lock", MAP]);
    let out = env.run(&ws, "alice", &["edit", MAP]);
    assert!(!out.status.success());
    let err = text(&out);
    assert!(
        err.contains("locked by bob") && err.contains("--yes"),
        "{err}"
    );
    assert!(
        err.contains("cannot be pushed or merged") && !err.contains("offline"),
        "{err}"
    );
    assert!(!writable(&ws));

    let out = env.run(&ws, "alice", &["edit", "--yes", MAP]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("locked by bob"));
    assert!(writable(&ws));
}

#[test]
fn edit_works_as_before_when_the_server_cannot_be_reached() {
    let env = start();
    env.seed("alice", MAP, "map one", None);
    let ws = clone(&env);
    let out = env.run_with_vars(
        &ws,
        "alice",
        &["edit", MAP],
        "UTC",
        &[("PYN_SERVER", "http://127.0.0.1:9")],
    );
    assert!(out.status.success(), "{}", text(&out));
    assert!(writable(&ws));
}

#[test]
fn add_says_who_holds_a_file_and_what_an_unheld_one_needs() {
    let env = start();
    env.seed("alice", MAP, "map one", None);
    let ws = clone(&env);
    let home = env.dir("home");
    env.ok(&ws, "alice", &["edit", MAP]);
    std::fs::write(ws.join(MAP), "map edited").unwrap();

    env.ok(&home, "bob", &["--repo", REPO, "lock", MAP]);
    let err = text(&env.run(&ws, "alice", &["add", MAP]));
    assert!(
        err.contains(&format!(
            "{MAP} is locked by bob; your change cannot be pushed or merged"
        )),
        "{err}"
    );
    assert!(!err.contains("offline"));
    env.ok(&home, "bob", &["--repo", REPO, "unlock", MAP]);
    std::fs::write(ws.join(MAP), "map edited again").unwrap();
    let out = env.run(&ws, "alice", &["add", MAP]);
    let err = text(&out);
    assert!(
        err.contains(&format!(
            "{MAP} needs its lock before it can be pushed: `pyn lock {MAP}`"
        )),
        "{err}"
    );
}
