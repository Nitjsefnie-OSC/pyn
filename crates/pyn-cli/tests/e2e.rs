//! End to end: the real `pyn` and `pyn-server` binaries (in-memory store) against real temporary repositories.
//! The git binary appears only as an oracle for what git itself reports.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::common;

use common::gitfix::snapshot;
use common::real::{POLICY, Server};

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new(crate::gitsrv::program("git"))
        .args(args)
        .current_dir(cwd)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Author")
        .env("GIT_AUTHOR_EMAIL", "author@example.com")
        .env("GIT_COMMITTER_NAME", "Committer")
        .env("GIT_COMMITTER_EMAIL", "committer@example.com")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A git repository made by git itself: two commits, one untracked file.
fn git_repo(server: &Server, name: &str) -> PathBuf {
    let dir = server.dir(name);
    git(&dir, &["init", "-q", "-b", "main"]);
    std::fs::write(dir.join("README.md"), "hello\n").unwrap();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/lib.rs"), "fn a() {}\n").unwrap();
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-q", "-m", "first"]);
    std::fs::write(dir.join("src/lib.rs"), "fn a() {}\nfn b() {}\n").unwrap();
    git(&dir, &["commit", "-q", "-am", "second"]);
    std::fs::write(dir.join("scratch.txt"), "untracked\n").unwrap();
    dir
}

fn changed(before: &BTreeMap<String, String>, after: &BTreeMap<String, String>) -> Vec<String> {
    let mut paths: Vec<String> = after
        .keys()
        .filter(|k| before.get(*k) != after.get(*k))
        .chain(before.keys().filter(|k| !after.contains_key(*k)))
        .cloned()
        .collect();
    paths.sort();
    paths
}

fn read_only(path: &Path) -> bool {
    std::fs::metadata(path).unwrap().permissions().readonly()
}

fn porcelain_paths(out: &str) -> Vec<String> {
    let mut rows = common::gitfix::porcelain(out);
    rows.sort();
    rows
}

#[test]
fn convert_in_a_git_repository_changes_only_the_exclude_file_and_pyn_folder() {
    let server = Server::start();
    let repo = git_repo(&server, "repo");
    let status = git(&repo, &["status", "--porcelain"]);
    let before = snapshot(&repo);

    let out = server.ok(&repo, "-", &["convert"]);
    assert!(out.contains("added .pyn/"), "{out}");
    let after = snapshot(&repo);
    assert_eq!(
        changed(&before, &after),
        [
            ".git/info/exclude",
            ".pyn",
            ".pyn/local_only",
            ".pyn/local_only/repo.toml"
        ]
    );
    assert_eq!(git(&repo, &["status", "--porcelain"]), status);
    assert!(
        git(&repo, &["check-ignore", ".pyn/local_only"]).contains(".pyn"),
        "git ignores the pyn folder"
    );

    let again = server.ok(&repo, "-", &["convert"]);
    assert!(again.contains("already excluded"), "{again}");
    assert_eq!(snapshot(&repo), after, "convert is idempotent");
}

#[test]
fn clone_into_a_clean_folder() {
    let server = Server::with_game();
    server.seed("Source/a.cpp", "int a;");
    server.seed("Content/m.umap", "map one");

    let ws = server.dir("clean").join("game");
    let out = server.ok(
        &server.dir("elsewhere"),
        "alice",
        &["clone", &server.source(), ws.to_str().unwrap()],
    );
    assert!(out.contains("cloned"), "{out}");
    assert_eq!(
        std::fs::read_to_string(ws.join("Source/a.cpp")).unwrap(),
        "int a;"
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("Content/m.umap")).unwrap(),
        "map one"
    );
    assert!(!read_only(&ws.join("Source/a.cpp")));
    assert!(read_only(&ws.join("Content/m.umap")));
    assert!(ws.join(".pyn/pyn.toml").is_file());
    assert!(ws.join(".pyn/local_only/config.toml").is_file());
    assert!(
        server
            .ok(&ws, "alice", &["status"])
            .contains("everything is up to date")
    );
}

#[test]
fn clone_inside_a_git_repository_is_its_own_pyn_workspace() {
    let server = Server::with_game();
    server.seed("Source/a.cpp", "int a;");
    let repo = git_repo(&server, "outer");
    let status = git(&repo, &["status", "--porcelain"]);
    let git_before = snapshot(&repo.join(".git"));

    let ws = repo.join("vendor/game");
    server.ok(
        &repo,
        "alice",
        &["clone", &server.source(), ws.to_str().unwrap()],
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("Source/a.cpp")).unwrap(),
        "int a;"
    );
    assert!(
        server
            .ok(&ws, "alice", &["status"])
            .contains("everything is up to date")
    );
    assert!(server.ok(&ws, "alice", &["whoami"]).starts_with("alice"));
    assert_eq!(
        snapshot(&repo.join(".git")),
        git_before,
        "nothing under .git changes"
    );

    let after = git(&repo, &["status", "--porcelain"]);
    assert_eq!(
        after.lines().collect::<Vec<_>>(),
        ["?? scratch.txt", "?? vendor/"],
        "git sees the clone as one untracked folder (was {status:?})"
    );

    let outer = server.ok(&repo, "-", &["status"]);
    assert!(
        outer.contains("README.md") || outer.contains("scratch.txt"),
        "{outer}"
    );
}

#[test]
fn lock_edit_and_commit_an_exclusive_file() {
    let server = Server::with_game();
    server.seed("Content/m.umap", "map one");
    let ws = server.dir("ws").join("game");
    server.ok(
        &server.dir("home"),
        "alice",
        &["clone", &server.source(), ws.to_str().unwrap()],
    );
    let file = ws.join("Content/m.umap");
    assert!(read_only(&file));

    server.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    assert!(!read_only(&file));
    let (_, err) = server.fails(&ws, "bob", &["lock", "Content/m.umap"]);
    assert!(err.contains("locked by alice"), "{err}");
    assert!(
        server
            .ok(&ws, "alice", &["locks"])
            .contains("Content/m.umap")
    );

    std::fs::write(&file, "map two").unwrap();
    server.ok(&ws, "alice", &["commit", "Content/m.umap", "-m", "second"]);
    server.ok(&ws, "alice", &["push"]);
    assert!(read_only(&file), "push locks the file down again");
    assert!(
        !server
            .ok(&ws, "alice", &["locks"])
            .contains("Content/m.umap")
    );
    assert_eq!(
        server
            .ok(&ws, "alice", &["log", "Content/m.umap"])
            .lines()
            .count(),
        3
    );
}

#[test]
fn a_path_goes_exclusive_to_shared_and_back_through_policy_commits() {
    let server = Server::with_game();
    server.seed("Content/m.umap", "map one");
    let ws = server.dir("ws").join("game");
    server.ok(
        &server.dir("home"),
        "alice",
        &["clone", &server.source(), ws.to_str().unwrap()],
    );
    server.ok(&ws, "alice", &["lock", "Content/m.umap"]);

    let shared = POLICY.replace("[exclusive]\npaths = [\"Content/\"]\n", "");
    std::fs::write(ws.join("shared.toml"), &shared).unwrap();
    let preview = server.ok(&ws, "alice", &["policy", "preview", "shared.toml"]);
    assert!(
        preview.contains("exclusive -> shared") && preview.contains("Content/m.umap"),
        "{preview}"
    );
    assert!(preview.contains("would release alice's lock"), "{preview}");

    server.ok(&ws, "alice", &["lock", ".pyn/pyn.toml"]);
    std::fs::write(ws.join(".pyn/pyn.toml"), &shared).unwrap();
    server.ok(
        &ws,
        "alice",
        &["commit", ".pyn/pyn.toml", "-m", "Content is shared"],
    );
    server.ok(&ws, "alice", &["push"]);
    assert!(
        !server
            .ok(&ws, "alice", &["locks"])
            .contains("Content/m.umap"),
        "lock released"
    );
    let log = server.ok(&ws, "alice", &["log", "Content/m.umap"]);
    assert_eq!(log.lines().count(), 2, "history intact: {log}");
    let audit = server.ok(&ws, "alice", &["audit", "--action", "mode_converted"]);
    assert!(
        audit.contains("Content/m.umap"),
        "conversion reported: {audit}"
    );

    std::fs::write(ws.join("Content/m.umap"), "map shared edit").unwrap();
    server.ok(
        &ws,
        "alice",
        &["commit", "Content/m.umap", "-m", "no lock needed"],
    );
    server.ok(&ws, "alice", &["push"]);

    server.ok(&ws, "alice", &["lock", ".pyn/pyn.toml"]);
    std::fs::write(ws.join(".pyn/pyn.toml"), POLICY).unwrap();
    server.ok(
        &ws,
        "alice",
        &[
            "commit",
            ".pyn/pyn.toml",
            "-m",
            "Content is exclusive again",
        ],
    );
    server.ok(&ws, "alice", &["push"]);
    let log = server.ok(&ws, "alice", &["log", "Content/m.umap"]);
    assert_eq!(
        log.lines().count(),
        4,
        "shared edit and conversion revision kept: {log}"
    );
    let (_, err) = server.fails(
        &server.dir("outside"),
        "bob",
        &[
            "--repo",
            "alice/game",
            "commit",
            "Content/m.umap",
            "--file",
            ws.join("shared.toml").to_str().unwrap(),
            "-m",
            "sneaky",
        ],
    );
    assert!(err.contains("lock"), "{err}");
    server.ok(&ws, "alice", &["update"]);
    server.ok(&ws, "alice", &["lock", "Content/m.umap"]);
}

/// Two people, two workspaces, one file that is exclusive, shared, exclusive, shared; one of them is behind throughout.
#[test]
fn a_file_changes_mode_three_times_between_two_people_and_keeps_its_whole_history() {
    const PATH: &str = "Content/m.umap";
    let server = Server::with_game();
    server.seed(PATH, "seed");
    let (alice, bob) = (
        server.dir("alice-ws").join("game"),
        server.dir("bob-ws").join("game"),
    );
    for (ws, user) in [(&alice, "alice"), (&bob, "bob")] {
        server.ok(
            &server.dir("home"),
            user,
            &["clone", &server.source(), ws.to_str().unwrap()],
        );
    }
    let policy = |exclusive: bool| {
        if exclusive {
            POLICY.to_string()
        } else {
            POLICY.replace("[exclusive]\npaths = [\"Content/\"]\n", "")
        }
    };
    let change_policy = |ws: &Path, exclusive: bool, message: &str| {
        server.ok(ws, "alice", &["lock", ".pyn/pyn.toml"]);
        std::fs::write(ws.join(".pyn/pyn.toml"), policy(exclusive)).unwrap();
        server.ok(ws, "alice", &["commit", ".pyn/pyn.toml", "-m", message]);
        server.ok(ws, "alice", &["push"]);
    };
    let write = |ws: &Path, user: &str, text: &str, locked: bool| {
        if locked {
            server.ok(ws, user, &["lock", PATH]);
        }
        std::fs::write(ws.join(PATH), text).unwrap();
        server.ok(ws, user, &["commit", PATH, "-m", text]);
        server.ok(ws, user, &["push"]);
    };
    let held = |user: &str| server.ok(&alice, user, &["locks"]).contains(PATH);

    write(&alice, "alice", "S1 alice", true);
    server.ok(&bob, "bob", &["lock", PATH]);
    change_policy(&alice, false, "policy: shared");
    assert!(
        !held("alice"),
        "a lock does not survive the file turning shared"
    );

    write(&alice, "alice", "S2 alice", false);
    change_policy(&alice, true, "policy: exclusive");

    server.ok(&bob, "bob", &["update"]);
    write(&bob, "bob", "S3 bob", true);
    server.ok(&alice, "alice", &["update"]);
    change_policy(&alice, false, "policy: shared again");

    write(&alice, "alice", "S4 alice", false);
    server.ok(&bob, "bob", &["update"]);
    write(&bob, "bob", "S4 bob", false);
    server.ok(&alice, "alice", &["update"]);
    assert!(!held("alice"), "a shared file keeps no lock");

    let log = |ws: &Path, user: &str| -> Vec<serde_json::Value> {
        let out = server.ok(ws, user, &["log", "--json", PATH]);
        let doc: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        doc["entries"].as_array().unwrap().clone()
    };
    let entries = log(&alice, "alice");
    let mut versions: Vec<&serde_json::Value> = entries
        .iter()
        .filter(|e| {
            let said = e["summary"].as_str().unwrap();
            !said.starts_with("Convert to exclusive") && !said.starts_with("policy:")
        })
        .collect();
    versions.reverse();
    let said: Vec<(&str, &str)> = versions
        .iter()
        .map(|e| {
            (
                e["summary"].as_str().unwrap(),
                e["author"].as_str().unwrap(),
            )
        })
        .collect();
    let want = [
        ("seed", "alice"),
        ("S1 alice", "alice"),
        ("S2 alice", "alice"),
        ("S3 bob", "bob"),
        ("S4 alice", "alice"),
        ("S4 bob", "bob"),
    ];
    assert_eq!(said, want, "each commit once, oldest first");
    let commits: std::collections::BTreeSet<&str> = entries
        .iter()
        .map(|e| e["commit"].as_str().unwrap())
        .collect();
    assert_eq!(commits.len(), entries.len(), "no commit twice: {entries:?}");

    let numbers: Vec<u64> = entries
        .iter()
        .rev()
        .filter(|e| e["mode"] == "exclusive" && e["deleted"] == false)
        .map(|e| e["revision"].as_u64().unwrap())
        .collect();
    assert_eq!(
        numbers.len(),
        4,
        "seed, S1, the conversion and S3: {numbers:?}"
    );
    assert!(numbers.windows(2).all(|w| w[0] < w[1]), "{numbers:?}");

    for (summary, _) in want {
        let entry = versions.iter().find(|e| e["summary"] == summary).unwrap();
        let commit = entry["commit"].as_str().unwrap();
        let got = server.ok(&alice, "alice", &["get", "--commit", commit, PATH]);
        assert_eq!(got.trim(), summary, "the version at commit {commit}");
        if entry["mode"] == "exclusive" {
            let rev = entry["revision"].as_u64().unwrap().to_string();
            let got = server.ok(&alice, "alice", &["get", "--rev", &rev, PATH]);
            assert_eq!(got.trim(), summary, "r{rev}");
        }
    }

    for summary in ["S1 alice", "S2 alice", "S3 bob", "S4 alice"] {
        let entry = versions.iter().find(|e| e["summary"] == summary).unwrap();
        let commit = entry["commit"].as_str().unwrap();
        server.ok(&alice, "alice", &["checkout", commit, "--", PATH]);
        let back = format!("back to {summary}");
        server.ok(&alice, "alice", &["commit", PATH, "-m", &back]);
        server.ok(&alice, "alice", &["push"]);
        server.ok(&bob, "bob", &["update"]);
        for ws in [&alice, &bob] {
            let now = std::fs::read_to_string(ws.join(PATH)).unwrap();
            assert_eq!(now.trim(), summary);
            assert_eq!(
                std::fs::read_to_string(ws.join(".pyn/pyn.toml")).unwrap(),
                policy(false)
            );
        }
    }
    assert_eq!(
        log(&bob, "bob").len(),
        log(&alice, "alice").len(),
        "both see the same history"
    );
}

#[test]
fn shared_files_go_through_add_and_commit() {
    let server = Server::with_game();
    server.seed("Source/a.cpp", "int a;");
    let ws = server.dir("ws").join("game");
    server.ok(
        &server.dir("home"),
        "alice",
        &[
            "clone",
            "--no-local-store",
            &server.source(),
            ws.to_str().unwrap(),
        ],
    );

    std::fs::write(ws.join("Source/a.cpp"), "int a = 1;").unwrap();
    std::fs::write(ws.join("Source/b.cpp"), "int b;").unwrap();
    let status = server.ok(&ws, "alice", &["status"]);
    assert!(
        status.contains("Source/a.cpp") && status.contains("Source/b.cpp"),
        "{status}"
    );

    server.ok(&ws, "alice", &["add", "Source/a.cpp", "Source/b.cpp"]);
    let out = server.ok(&ws, "alice", &["commit", "-m", "edit a, add b"]);
    assert!(
        out.contains("now at commit") || out.contains("committed"),
        "{out}"
    );
    assert!(
        server
            .ok(&ws, "alice", &["status"])
            .contains("everything is up to date")
    );

    let other = server.dir("other").join("game");
    server.ok(
        &server.dir("home2"),
        "alice",
        &[
            "clone",
            "--no-local-store",
            &server.source(),
            other.to_str().unwrap(),
        ],
    );
    assert_eq!(
        std::fs::read_to_string(other.join("Source/a.cpp")).unwrap(),
        "int a = 1;"
    );
    assert_eq!(
        std::fs::read_to_string(other.join("Source/b.cpp")).unwrap(),
        "int b;"
    );
}

#[test]
fn pyn_in_a_plain_git_repository_behaves_as_git_and_refuses_server_commands() {
    let server = Server::start();
    let repo = git_repo(&server, "plain");

    let status = server.ok(&repo, "-", &["status"]);
    assert_eq!(
        porcelain_paths(&status),
        git(&repo, &["status", "--porcelain"])
            .lines()
            .collect::<Vec<_>>()
    );
    let log = server.ok(&repo, "-", &["log"]);
    assert!(log.contains("first") && log.contains("second"), "{log}");

    let before = snapshot(&repo.join(".git"));
    server.ok(&repo, "-", &["diff"]);
    for args in [
        vec!["policy", "preview", "x.toml"],
        vec!["audit"],
        vec!["verify"],
        vec!["summary"],
    ] {
        let (code, err) = server.fails(&repo, "-", &args);
        assert_eq!(code, 128, "{args:?}: {err}");
        assert!(
            err.contains(&format!(
                "`pyn {}` needs a pyn server, and this repository is a git repository; `pyn convert --home pyn` will move it to one",
                args[0]
            )),
            "{args:?}: {err}"
        );
    }
    assert_eq!(
        snapshot(&repo.join(".git")),
        before,
        "reads and refusals leave .git alone"
    );

    std::fs::write(repo.join("README.md"), "hello\nmore\n").unwrap();
    server.ok(&repo, "-", &["add", "README.md"]);
    server.ok(&repo, "-", &["commit", "-m", "third"]);
    assert_eq!(git(&repo, &["log", "--format=%s", "-1"]).trim(), "third");
    assert_eq!(
        git(&repo, &["status", "--porcelain"]).trim(),
        "?? scratch.txt"
    );
    git(&repo, &["fsck", "--no-progress"]);
}
