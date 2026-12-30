//! Repositories from the command line: create, list, delete, clone and remembering which one a workspace is.

use crate::common;
use crate::common::start_without_shared_numbers;

use common::{cell_rows, start, start_empty};
use pyn_core::ImageKind;
use pyn_core::clean_image::sample_image;

#[test]
fn explore_lists_public_repositories_whatever_the_role() {
    let env = start_empty();
    let home = env.dir("home");
    assert_eq!(
        env.ok(&home, "bob", &["repo", "explore"]).trim(),
        "no public repositories"
    );
    for (user, name, vis) in [
        ("alice", "alice/tools", "public"),
        ("alice", "alice/game", "private"),
        ("bob", "bob/notes", "public"),
        ("bob", "bob/docs", "public"),
    ] {
        env.ok(&home, user, &["repo", "create", name, "--visibility", vis]);
    }
    let listed = env.ok(&home, "alice", &["repo", "explore"]);
    assert_eq!(
        cell_rows(&listed),
        [
            ["ROLE", "REPOSITORY"],
            ["admin", "alice/tools"],
            ["-", "bob/docs"],
            ["-", "bob/notes"]
        ]
    );
    let capped = env.ok(&home, "alice", &["repo", "explore", "--limit", "2"]);
    assert_eq!(cell_rows(&capped).len(), 3, "{capped}");
}

#[test]
fn the_about_block_is_set_edited_and_shown() {
    let env = start_empty();
    let home = env.dir("home");
    env.ok(
        &home,
        "alice",
        &[
            "repo",
            "create",
            "alice/tools",
            "--description",
            "Build tools",
        ],
    );
    let field = |out: &str, key: &str| {
        out.lines()
            .find_map(|l| l.strip_prefix(key).map(|v| v.trim().to_string()))
            .unwrap_or_else(|| panic!("no {key} in {out}"))
    };
    let shown = env.ok(&home, "alice", &["repo", "show", "alice/tools"]);
    assert_eq!(field(&shown, "description"), "Build tools");
    assert_eq!(field(&shown, "links"), "-");

    let edited = env.ok(
        &home,
        "alice",
        &[
            "repo",
            "edit",
            "alice/tools",
            "--link",
            "Docs=https://example.com/docs?a=b",
            "--link",
            "Website=https://example.com",
            "--description",
            "",
        ],
    );
    assert_eq!(field(&edited, "description"), "-");
    assert_eq!(
        field(&edited, "links"),
        "Docs: https://example.com/docs?a=b"
    );
    assert!(
        edited
            .lines()
            .any(|l| l.trim() == "Website: https://example.com"),
        "{edited}"
    );
    assert_eq!(field(&edited, "topics"), "-");
    assert_eq!(
        field(&edited, "languages"),
        "-",
        "the starter policy is not code"
    );

    let tagged = env.ok(
        &home,
        "alice",
        &[
            "repo",
            "edit",
            "alice/tools",
            "--topic",
            "Rust",
            "--topic",
            "build",
        ],
    );
    assert_eq!(field(&tagged, "topics"), "rust, build");
    let untagged = env.ok(
        &home,
        "alice",
        &["repo", "edit", "alice/tools", "--no-topics"],
    );
    assert_eq!(field(&untagged, "topics"), "-");

    let refused = env.fails(
        &home,
        "alice",
        &["repo", "edit", "alice/tools", "--link", "Site=nope"],
    );
    assert!(refused.contains("invalid_request"), "{refused}");
    let unparsed = env.fails(
        &home,
        "alice",
        &[
            "repo",
            "edit",
            "alice/tools",
            "--link",
            "https://example.com",
        ],
    );
    assert!(unparsed.contains("NAME=URL"), "{unparsed}");
    let unlinked = env.ok(
        &home,
        "alice",
        &["repo", "edit", "alice/tools", "--no-links"],
    );
    assert_eq!(field(&unlinked, "links"), "-");
    let nothing = env.fails(&home, "alice", &["repo", "edit", "alice/tools"]);
    assert!(nothing.contains("nothing to change"), "{nothing}");
}

#[test]
fn an_icon_is_set_shown_refused_and_cleared() {
    let env = start_empty();
    let home = env.dir("home");
    env.ok(&home, "alice", &["repo", "create", "alice/tools"]);
    let good = home.join("icon.png");
    std::fs::write(&good, sample_image(ImageKind::Png, 1)).unwrap();
    let bad = home.join("icon.gif");
    std::fs::write(&bad, b"GIF89a....").unwrap();
    let icon = |out: &str| {
        out.lines()
            .find_map(|l| l.strip_prefix("icon").map(|v| v.trim().to_string()))
            .unwrap_or_else(|| panic!("no icon in {out}"))
    };
    let (good, bad) = (good.to_str().unwrap(), bad.to_str().unwrap());

    let shown = env.ok(&home, "alice", &["repo", "show", "alice/tools"]);
    assert_eq!(icon(&shown), "-");
    let err = env.fails(&home, "alice", &["repo", "icon", "set", "alice/tools", bad]);
    assert!(err.contains("unsupported_image"), "{err}");
    let out = env.ok(
        &home,
        "alice",
        &["repo", "icon", "set", "alice/tools", good],
    );
    assert!(out.contains("icon updated for alice/tools"), "{out}");
    let shown = env.ok(&home, "alice", &["repo", "show", "alice/tools"]);
    assert!(
        icon(&shown).starts_with("/v1/repos/alice/tools/icon?v="),
        "{shown}"
    );
    let err = env.fails(&home, "bob", &["repo", "icon", "set", "alice/tools", good]);
    assert!(err.contains("not_namespace_owner"), "{err}");

    let out = env.ok(&home, "alice", &["repo", "icon", "clear", "alice/tools"]);
    assert!(out.contains("icon removed from alice/tools"), "{out}");
    let shown = env.ok(&home, "alice", &["repo", "show", "alice/tools"]);
    assert_eq!(icon(&shown), "-");
}

#[test]
fn a_repository_is_forked_listed_and_shows_its_source() {
    let env = start_empty();
    let home = env.dir("home");
    env.ok(
        &home,
        "alice",
        &["repo", "create", "alice/tools", "--visibility", "public"],
    );
    let out = env.ok(
        &home,
        "bob",
        &["repo", "fork", "alice/tools", "--name", "mytools"],
    );
    assert!(out.contains("forked alice/tools to bob/mytools"), "{out}");
    let out = env.ok(
        &home,
        "bob",
        &[
            "repo",
            "fork",
            "alice/tools",
            "--name",
            "every",
            "--all-branches",
        ],
    );
    assert!(out.contains("forked alice/tools to bob/every"), "{out}");
    let shown = env.ok(&home, "bob", &["repo", "show", "bob/mytools"]);
    assert!(
        shown
            .lines()
            .any(|l| l.starts_with("forked from") && l.ends_with("alice/tools")),
        "{shown}"
    );
    let source = env.ok(&home, "bob", &["repo", "show", "alice/tools"]);
    assert!(
        source
            .lines()
            .any(|l| l.starts_with("forks") && l.ends_with('2')),
        "{source}"
    );
    let listed = env.ok(&home, "alice", &["repo", "forks", "alice/tools"]);
    let rows = cell_rows(&listed);
    assert_eq!(rows[0], ["VISIBILITY", "CREATED", "REPOSITORY"]);
    assert_eq!(
        (rows[1][0].as_str(), rows[1][2].as_str()),
        ("public", "bob/every")
    );
    assert_eq!(rows[2][2], "bob/mytools");

    env.ok(&home, "alice", &["repo", "create", "alice/secret"]);
    let refused = env.fails(
        &home,
        "alice",
        &["repo", "fork", "alice/secret", "--name", "copy"],
    );
    assert!(refused.contains("fork_forbidden"), "{refused}");
    env.ok(
        &home,
        "alice",
        &[
            "repo",
            "edit",
            "alice/secret",
            "--allow-private-forks",
            "true",
        ],
    );
    let out = env.ok(
        &home,
        "alice",
        &["repo", "fork", "alice/secret", "--name", "copy"],
    );
    assert!(out.contains("forked alice/secret to alice/copy"), "{out}");
}

#[test]
fn stars_are_set_removed_and_listed() {
    let env = start_empty();
    let home = env.dir("home");
    env.ok(
        &home,
        "alice",
        &["repo", "create", "alice/tools", "--visibility", "public"],
    );

    let out = env.ok(&home, "bob", &["repo", "star", "alice/tools"]);
    assert!(out.contains("starred alice/tools (1 star)"), "{out}");
    let again = env.ok(&home, "bob", &["repo", "star", "alice/tools"]);
    assert!(again.contains("(1 star)"), "{again}");
    let missing = env.fails(&home, "bob", &["repo", "star", "alice/nothing"]);
    assert!(missing.contains("repo_not_found"), "{missing}");

    let listed = env.ok(&home, "bob", &["repo", "starred"]);
    let rows = cell_rows(&listed);
    assert_eq!(rows[0], ["STARRED", "STARS", "REPOSITORY"]);
    assert_eq!(rows[1][1..], ["1", "alice/tools"]);
    assert_eq!(
        env.ok(&home, "alice", &["repo", "starred", "bob"]),
        listed,
        "another account's list reads the same"
    );

    let out = env.ok(&home, "bob", &["repo", "unstar", "alice/tools"]);
    assert!(out.contains("unstarred alice/tools (0 stars)"), "{out}");
    assert_eq!(
        env.ok(&home, "bob", &["repo", "starred"]).trim(),
        "no starred repositories"
    );
}

#[test]
fn repositories_are_created_listed_and_deleted() {
    let env = start_empty();
    let home = env.dir("home");

    assert_eq!(
        env.ok(&home, "alice", &["repo", "list"]).trim(),
        "no repositories"
    );
    let out = env.ok(&home, "alice", &["repo", "create", "game"]);
    assert!(out.contains("created alice/game"), "{out}");
    env.ok(
        &home,
        "alice",
        &[
            "repo",
            "create",
            "alice/tools",
            "--visibility",
            "public",
            "--lease-hours",
            "2",
        ],
    );
    env.ok(&home, "bob", &["repo", "create", "bob/notes"]);

    let listed = env.ok(&home, "alice", &["repo", "list", "--owner", "alice"]);
    assert_eq!(
        cell_rows(&listed),
        [
            ["VISIBILITY", "ROLE", "REPOSITORY"],
            ["private", "admin", "alice/game"],
            ["public", "admin", "alice/tools"]
        ]
    );
    assert_eq!(
        cell_rows(&env.ok(&home, "bob", &["repo", "list", "--owner", "bob"]))[1],
        ["private", "admin", "bob/notes"]
    );

    let taken = env.fails(&home, "alice", &["repo", "create", "game"]);
    assert!(taken.contains("repo_exists"), "{taken}");
    let elsewhere = env.fails(&home, "alice", &["repo", "create", "bob/game"]);
    assert!(elsewhere.contains("not_namespace_owner"), "{elsewhere}");
    let bad = env.fails(&home, "alice", &["repo", "create", "Not!Ok"]);
    assert!(bad.contains("invalid_repo_name"), "{bad}");
    let vis = env.fails(
        &home,
        "alice",
        &["repo", "create", "x", "--visibility", "odd"],
    );
    assert!(vis.contains("unknown visibility"), "{vis}");

    let foreign = env.fails(&home, "bob", &["repo", "delete", "alice/game", "--yes"]);
    assert!(foreign.contains("not_namespace_owner"), "{foreign}");
    let out = env.ok(&home, "alice", &["repo", "delete", "alice/game", "--yes"]);
    assert!(out.contains("deleted alice/game"), "{out}");
    assert_eq!(
        cell_rows(&env.ok(&home, "alice", &["repo", "list", "--owner", "alice"]))[1],
        ["public", "admin", "alice/tools"]
    );
}

#[test]
fn repository_names_are_url_forms_and_resolve_ignoring_case() {
    let env = start_empty();
    let home = env.dir("home");
    let out = env.ok(
        &home,
        "alice",
        &["repo", "create", "My Game", "--no-policy"],
    );
    assert!(out.contains("created alice/my-game"), "{out}");
    let taken = env.fails(&home, "alice", &["repo", "create", "MY  game"]);
    assert!(taken.contains("repo_exists"), "{taken}");

    let seed = env.dir("seed");
    std::fs::write(seed.join("f"), "x").unwrap();
    env.ok(
        &seed,
        "alice",
        &[
            "--repo",
            "alice/MY-GAME",
            "commit",
            "a.txt",
            "--file",
            "f",
            "-m",
            "seed",
        ],
    );
    let ws = env.dir("ws");
    let out = env.ok(
        &home,
        "alice",
        &["clone", &env.source("alice/my-game"), ws.to_str().unwrap()],
    );
    assert!(out.contains("cloned 1 files"), "{out}");
    let listed = env.ok(&home, "alice", &["repo", "list", "--owner", "alice"]);
    assert!(listed.contains("alice/my-game"), "{listed}");
}

#[test]
fn a_workspace_remembers_its_repository() {
    let env = start_empty();
    let home = env.dir("home");
    for name in ["one", "two"] {
        env.ok(&home, "alice", &["repo", "create", name, "--no-policy"]);
        let seed = env.dir(&format!("seed-{name}"));
        std::fs::write(seed.join("f"), format!("from {name}")).unwrap();
        env.ok(
            &seed,
            "alice",
            &[
                "--repo",
                &format!("alice/{name}"),
                "commit",
                &format!("{name}.txt"),
                "--file",
                "f",
                "-m",
                "seed",
            ],
        );
    }

    let ws = env.dir("ws-one");
    let out = env.ok(
        &home,
        "alice",
        &["clone", &env.source("alice/one"), ws.to_str().unwrap()],
    );
    assert!(out.contains("cloned 1 files from alice/one"), "{out}");
    let ws = pyn_git::canonicalize(&ws).unwrap();
    let config = std::fs::read_to_string(ws.join(".pyn/local_only/config.toml")).unwrap();
    assert!(config.contains("repo = \"alice/one\""), "{config}");
    assert!(ws.join("one.txt").is_file() && !ws.join("two.txt").exists());

    let files = env.ok(&ws, "alice", &["files"]);
    assert!(
        files.contains("one.txt") && !files.contains("two.txt"),
        "{files}"
    );
    assert!(
        env.ok(&ws, "alice", &["status"])
            .contains("everything is up to date")
    );
    let who = env.ok(&ws, "alice", &["whoami"]);
    assert!(
        who.starts_with("alice\t") && who.contains("checkin"),
        "{who}"
    );

    let flagged = env.ok(&ws, "alice", &["--repo", "alice/two", "files"]);
    assert!(
        flagged.contains("two.txt") && !flagged.contains("one.txt"),
        "{flagged}"
    );

    let outside = env.fails(&home, "alice", &["files"]);
    assert!(outside.contains("no repository"), "{outside}");
    assert!(env.ok(&home, "alice", &["whoami"]).trim() == "alice");
}

#[test]
fn clone_takes_a_server_address_or_a_bare_name_and_names_the_folder_after_the_repo() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "int a;", None);
    let home = env.dir("home");

    let out = env.ok(&home, "alice", &["clone", &env.source("alice/game")]);
    assert!(out.contains("cloned 1 files from alice/game"), "{out}");
    assert!(home.join("game/Source/a.cpp").is_file());

    let out = env.ok(&home, "alice", &["clone", "alice/game", "second"]);
    assert!(out.contains("from alice/game"), "{out}");
    assert!(home.join("second/Source/a.cpp").is_file());

    let missing = env.fails(
        &home,
        "alice",
        &["clone", &env.source("alice/nope"), "third"],
    );
    assert!(missing.contains("repo_not_found"), "{missing}");
    let malformed = env.fails(&home, "alice", &["clone", "just-a-name", "fourth"]);
    assert!(malformed.contains("owner/name"), "{malformed}");
}

#[test]
fn tokens_are_made_for_the_current_or_named_repositories() {
    let env = start();
    let home = env.dir("home");
    let token = env.ok(
        &home,
        "alice",
        &["token", "create", "ci", "--permissions", "contents:read"],
    );
    assert!(token.trim().starts_with("pyn_"), "{token}");

    let listed = env.ok(&home, "alice", &["token", "list"]);
    assert!(listed.contains("ci"), "{listed}");

    let bare = start_empty();
    let none = bare.fails(
        &bare.dir("home"),
        "alice",
        &["token", "create", "ci", "--permissions", "contents:read"],
    );
    assert!(none.contains("--repos"), "{none}");
}

#[test]
fn ls_and_summary_show_the_landing_page_data() {
    let env = start_without_shared_numbers();
    env.seed("alice", "Source/a.cpp", "int a;", None);
    let home = env.dir("home");
    env.ok(&home, "alice", &["lock", "Content/m.umap"]);

    let root = env.ok(&home, "alice", &["ls"]);
    let rows = cell_rows(&root);
    assert_eq!(
        rows[0],
        ["MODE", "LOCKED BY", "NAME", "LAST CHANGE"],
        "{root}"
    );
    assert!(
        rows.iter()
            .any(|r| r == &["shared", "-", "Source/", "seed (alice)"]),
        "{root}"
    );
    assert!(
        rows.iter()
            .any(|r| r[..3] == ["exclusive", "-", "Content/"]),
        "{root}"
    );
    let content = cell_rows(&env.ok(&home, "alice", &["ls", "Content"]));
    assert!(
        content
            .iter()
            .any(|r| r[..3] == ["exclusive", "alice", "m.umap"]),
        "{content:?}"
    );
    let missing = env.fails(&home, "alice", &["ls", "Nope"]);
    assert!(missing.contains("path_not_found"), "{missing}");

    let summary = env.ok(&home, "alice", &["summary"]);
    assert!(summary.contains("main (1 branch), 1 file ("), "{summary}");
    let rows = cell_rows(&summary);
    assert!(
        rows.iter().any(|r| r == &["LOCKED BY", "PATH"]),
        "{summary}"
    );
    assert!(
        rows.iter().any(|r| r == &["alice", "Content/m.umap"]),
        "{summary}"
    );
    assert!(
        rows.iter()
            .any(|r| r == &["WHEN", "ACTOR", "ACTION", "PATH"]),
        "{summary}"
    );
    assert!(summary.contains("checkout"), "{summary}");
}

#[test]
fn a_new_repository_starts_with_a_policy_file_the_owner_can_replace() {
    let env = start_empty();
    let home = env.dir("home");

    let out = env.ok(&home, "alice", &["repo", "create", "plain"]);
    assert!(out.contains("added .pyn/pyn.toml"), "{out}");
    let files = env.ok(&home, "alice", &["--repo", "alice/plain", "files"]);
    assert!(
        cell_rows(&files)
            .iter()
            .any(|r| r.contains(&".pyn/pyn.toml".to_string())
                && r.contains(&"exclusive".to_string())),
        "{files}"
    );
    let shown = env.ok(
        &home,
        "alice",
        &["--repo", "alice/plain", "get", ".pyn/pyn.toml"],
    );
    assert_eq!(shown, pyn_core::rules::DEFAULT_INITIAL_POLICY);

    let ws = env.dir("ws-plain");
    env.ok(
        &home,
        "alice",
        &["clone", &env.source("alice/plain"), ws.to_str().unwrap()],
    );
    assert!(ws.join(".pyn/pyn.toml").is_file());

    let custom = env.dir("custom");
    std::fs::write(custom.join("p.toml"), "[meta]\ndefault = \"shared\"\n").unwrap();
    env.ok(
        &custom,
        "alice",
        &["repo", "create", "open", "--policy", "p.toml"],
    );
    std::fs::write(custom.join("a.txt"), "a").unwrap();
    env.ok(
        &custom,
        "alice",
        &[
            "--repo",
            "alice/open",
            "commit",
            "a.txt",
            "--file",
            "a.txt",
            "-m",
            "a",
        ],
    );

    let bad = custom.join("bad.toml");
    std::fs::write(&bad, "[exlusive]\n").unwrap();
    let err = env.fails(
        &custom,
        "alice",
        &[
            "repo",
            "create",
            "broken",
            "--policy",
            bad.to_str().unwrap(),
        ],
    );
    assert!(err.contains("invalid_rules"), "{err}");

    env.ok(&home, "alice", &["repo", "create", "bare", "--no-policy"]);
    let files = env.ok(&home, "alice", &["--repo", "alice/bare", "files"]);
    assert!(!files.contains("pyn.toml"), "{files}");

    let clash = env.fails(
        &home,
        "alice",
        &["repo", "create", "x", "--no-policy", "--policy", "p.toml"],
    );
    assert!(clash.contains("cannot be used with"), "{clash}");
}

#[test]
fn repo_create_takes_a_lock_limit_that_lock_enforces() {
    let env = start_empty();
    let home = env.dir("home");
    env.ok(
        &home,
        "alice",
        &["repo", "create", "game", "--max-locks", "1", "--no-policy"],
    );
    let run = |tail: &[&'static str]| -> Vec<&'static str> {
        ["--repo", "alice/game"]
            .into_iter()
            .chain(tail.iter().copied())
            .collect()
    };
    env.ok(&home, "alice", &run(&["lock", "Content/a.umap"]));
    let err = env.fails(&home, "alice", &run(&["lock", "Content/b.umap"]));
    assert!(err.contains("lock_limit_reached"), "{err}");
    assert!(err.contains("1 lock"), "{err}");
    env.ok(&home, "alice", &run(&["unlock", "Content/a.umap"]));
    env.ok(&home, "alice", &run(&["lock", "Content/b.umap"]));

    let bad = env.fails(
        &home,
        "alice",
        &["repo", "create", "other", "--max-locks", "0", "--no-policy"],
    );
    assert!(bad.contains("invalid_request"), "{bad}");
}

#[test]
fn lock_renew_extends_held_locks_without_taking_a_slot() {
    let env = start_empty();
    let home = env.dir("home");
    env.ok(
        &home,
        "alice",
        &["repo", "create", "game", "--max-locks", "1", "--no-policy"],
    );
    let run = |tail: &[&'static str]| -> Vec<&'static str> {
        ["--repo", "alice/game"]
            .into_iter()
            .chain(tail.iter().copied())
            .collect()
    };
    env.ok(&home, "alice", &run(&["lock", "Content/a.umap"]));
    let all = env.ok(&home, "alice", &run(&["lock", "--renew"]));
    assert!(all.contains("renewed Content/a.umap until"), "{all}");
    let doc = env.ok(
        &home,
        "alice",
        &run(&["--json", "lock", "--renew", "Content/a.umap"]),
    );
    let doc: serde_json::Value = serde_json::from_str(doc.trim()).unwrap();
    assert_eq!(doc["version"], 1);
    assert_eq!(doc["renewed"][0]["path"], "Content/a.umap");
    assert_eq!(doc["at_limit"], serde_json::json!([]));

    let err = env.fails(&home, "alice", &run(&["lock", "--renew", "Content/b.umap"]));
    assert!(err.contains("not_lock_holder"), "{err}");
    let two = env.fails(
        &home,
        "alice",
        &run(&["lock", "Content/a.umap", "Content/b.umap"]),
    );
    assert!(
        two.contains("lock_limit_reached") && two.contains("1 of 2 paths not locked"),
        "{two}"
    );
    env.ok(&home, "alice", &run(&["unlock", "Content/a.umap"]));
    let none = env.ok(&home, "alice", &run(&["lock", "--renew"]));
    assert!(none.contains("no locks to renew"), "{none}");
}

#[test]
fn the_owner_changes_a_repositorys_visibility() {
    let env = start_empty();
    let home = env.dir("home");
    env.ok(&home, "alice", &["repo", "create", "notes", "--no-policy"]);
    let visibility = || {
        let listed = env.ok(&home, "alice", &["repo", "list"]);
        cell_rows(&listed)[1][0].clone()
    };
    assert_eq!(visibility(), "private");

    let out = env.ok(
        &home,
        "alice",
        &["repo", "visibility", "alice/notes", "public"],
    );
    assert!(out.contains("alice/notes is now public"), "{out}");
    assert_eq!(visibility(), "public");

    let denied = env.fails(
        &home,
        "bob",
        &["repo", "visibility", "alice/notes", "private"],
    );
    assert!(denied.contains("not_namespace_owner"), "{denied}");
    let bad = env.fails(
        &home,
        "alice",
        &["repo", "visibility", "alice/notes", "odd"],
    );
    assert!(bad.contains("unknown visibility"), "{bad}");

    env.ok(
        &home,
        "alice",
        &["repo", "visibility", "alice/notes", "private"],
    );
    assert_eq!(visibility(), "private");
}

#[test]
fn lock_outside_a_workspace_takes_the_servers_head() {
    let env = start();
    env.seed("alice", "Content/m.umap", "one", None);
    env.seed("alice", "Content/m.umap", "two", Some(1));
    let home = env.dir("home");
    let out = env.ok(&home, "alice", &["lock", "Content/m.umap"]);
    assert!(out.contains("locked Content/m.umap"), "{out}");
    env.ok(&home, "alice", &["unlock", "Content/m.umap"]);

    env.ok(&home, "alice", &["lock", "Content/maps/new.umap"]);

    let stale = env.fails(&home, "alice", &["lock", "Content/m.umap", "--base", "1"]);
    assert!(stale.contains("stale_base"), "{stale}");
    assert!(stale.contains("--base"), "{stale}");
}

#[test]
fn repo_delete_checks_the_role_before_asking() {
    let env = common::start_with_repo_and_accounts(&["bob"]);
    let home = env.dir("home");
    env.ok(
        &home,
        "alice",
        &["member", "set", "bob", "writer", "--repo", "alice/game"],
    );
    let out = env.run_stdin(
        &home,
        "bob",
        &["repo", "delete", "alice/game"],
        "alice/game\n",
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("bob may not delete alice/game"), "{err}");
    assert!(!err.contains("Type the repository name"), "{err}");

    env.ok(
        &home,
        "alice",
        &["member", "set", "bob", "admin", "--repo", "alice/game"],
    );
    let out = env.run_stdin(
        &home,
        "bob",
        &["repo", "delete", "alice/game"],
        "alice/game\n",
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("bob may not delete alice/game"), "{err}");
    assert!(!err.contains("Type the repository name"), "{err}");

    let out = env.run_stdin(
        &home,
        "alice",
        &["repo", "delete", "alice/game"],
        "alice/game\n",
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("deleted alice/game"));

    let env = start_empty();
    let home = env.dir("home");
    env.ok(&home, "alice", &["repo", "create", "notes", "--no-policy"]);
    let token = env.ok(
        &home,
        "alice",
        &[
            "token",
            "create",
            "ci",
            "--permissions",
            "contents:read",
            "--repos",
            "alice/notes",
        ],
    );
    let narrow = env.run_with_token(&home, token.trim(), &["repo", "delete", "alice/notes"]);
    let err = String::from_utf8_lossy(&narrow.stderr);
    assert!(!narrow.status.success(), "{err}");
    assert!(err.contains("may not delete alice/notes"), "{err}");
    assert!(!err.contains("Type the repository name"), "{err}");
}
