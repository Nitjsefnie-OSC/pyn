//! `pyn rebase` over unpublished local commits in a workspace with `local_store` on, against a real server. Real git
//! reads the store as an oracle for semantics only.

use crate::common;
use crate::local_pick::{
    NEW, SHARE_ALL, add_under_a_sharing_policy, clone_with, exclusive_on_the_servers_feature,
    exclusive_on_the_servers_main, seeded, stops_on_exclusive,
};

use std::path::{Path, PathBuf};
use std::process::Command;

use common::{Env, REPO, start};

fn git(ws: &Path, args: &[&str]) -> String {
    let out = Command::new(crate::gitsrv::program("git"))
        .arg("--git-dir")
        .arg(ws.join(".pyn/local_only/store"))
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn read(ws: &Path, path: &str) -> String {
    std::fs::read_to_string(ws.join(path)).unwrap()
}

fn write(ws: &Path, path: &str, text: &str) {
    let target = ws.join(path);
    if target.exists() {
        let mut perms = std::fs::metadata(&target).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        std::fs::set_permissions(&target, perms).unwrap();
    }
    if let Some(dir) = target.parent() {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(target, text).unwrap();
}

fn commit_local(env: &Env, ws: &Path, path: &str, text: &str, message: &str) {
    write(ws, path, text);
    env.ok(ws, "alice", &["add", path]);
    env.ok(ws, "alice", &["commit", "-m", message]);
}

/// Three local commits on top of the fetched tip: `one` and `two` change `a.cpp` and `b.cpp`, `three` adds `c.cpp`.
fn with_local() -> (Env, PathBuf) {
    with_seeded(&[])
}

fn with_seeded(extra: &[(&str, &str)]) -> (Env, PathBuf) {
    let env = start();
    for (path, text) in extra {
        env.seed("alice", path, text, None);
    }
    env.seed("alice", "Source/a.cpp", "a0\n", None);
    env.seed("alice", "Source/b.cpp", "b0\n", None);
    env.seed("alice", "Content/m.umap", "map", None);
    let ws = env.dir("ws");
    let source = env.source(REPO);
    env.ok(
        &env.dir("home"),
        "alice",
        &[
            "clone",
            "--local-store",
            source.as_str(),
            ws.to_str().unwrap(),
        ],
    );
    let ws = pyn_git::canonicalize(&ws).unwrap();
    commit_local(&env, &ws, "Source/a.cpp", "a1\n", "one");
    commit_local(&env, &ws, "Source/b.cpp", "b1\n", "two");
    commit_local(&env, &ws, "Source/c.cpp", "c1\n", "three");
    (env, ws)
}

fn subjects(ws: &Path) -> String {
    git(ws, &["log", "--format=%s", "origin/main..main"])
}

/// An editor that replaces the sheet or message with `body`.
fn editor(env: &Env, ws: &Path, vars: &[(&str, &str)], args: &[&str]) -> std::process::Output {
    env.run_with_vars(ws, "alice", args, "UTC", vars)
}

fn script(dir: &Path, name: &str, body: &str) -> String {
    let path = dir.join(name);
    pyn_testkit::script::write_script(&path, &format!("{body}\n"));
    path.to_str().unwrap().to_string()
}

/// Rebases interactively with a sheet written by `sheet`, a function of the three commit ids (oldest first).
fn interactive(
    env: &Env,
    ws: &Path,
    sheet: impl Fn(&[String]) -> String,
    extra: &[&str],
) -> std::process::Output {
    let ids: Vec<String> = git(
        ws,
        &["log", "--reverse", "--format=%H", "origin/main..main"],
    )
    .lines()
    .map(str::to_string)
    .collect();
    let tools = env.dir("tools");
    let seq = script(
        &tools,
        "seq.sh",
        &format!("cat > \"$1\" <<'EOF'\n{}EOF", sheet(&ids)),
    );
    let msg = script(
        &tools,
        "msg.sh",
        "echo \"$(grep -v '^#' \"$1\" | grep -v '^$' | head -1) edited\" > \"$1\"",
    );
    let mut args = vec!["rebase", "-i"];
    args.extend(extra);
    editor(
        env,
        ws,
        &[
            ("GIT_SEQUENCE_EDITOR", seq.as_str()),
            ("GIT_EDITOR", msg.as_str()),
        ],
        &args,
    )
}

fn stdout(out: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn local_commits_are_reordered_and_the_history_stays_sound() {
    let (env, ws) = with_local();
    let out = interactive(
        &env,
        &ws,
        |i| format!("pick {}\npick {}\npick {}\n", i[2], i[0], i[1]),
        &[],
    );
    assert!(out.status.success(), "{}", stdout(&out));
    assert_eq!(subjects(&ws), "two\none\nthree\n");
    assert_eq!(read(&ws, "Source/a.cpp"), "a1\n");
    git(&ws, &["fsck", "--strict"]);
    env.ok(&ws, "alice", &["push"]);
}

#[test]
fn squash_fixup_reword_and_drop_rewrite_the_messages_and_trees() {
    let (env, ws) = with_local();
    let out = interactive(
        &env,
        &ws,
        |i| format!("pick {}\nfixup {}\nreword {}\n", i[0], i[1], i[2]),
        &[],
    );
    assert!(out.status.success(), "{}", stdout(&out));
    assert_eq!(subjects(&ws), "three edited\none\n");
    assert_eq!(
        git(&ws, &["show", "main~1:Source/b.cpp"]),
        "b1\n",
        "the fixup brought its change into the first commit"
    );

    let (env, ws) = with_local();
    let out = interactive(
        &env,
        &ws,
        |i| format!("pick {}\nsquash {}\ndrop {}\n", i[0], i[1], i[2]),
        &[],
    );
    assert!(out.status.success(), "{}", stdout(&out));
    assert_eq!(subjects(&ws), "one edited\n");
    assert!(
        !ws.join("Source/c.cpp").exists(),
        "the dropped commit is gone"
    );
    assert_eq!(read(&ws, "Source/b.cpp"), "b1\n");
    git(&ws, &["fsck", "--strict"]);
}

#[test]
fn autosquash_moves_fixup_commits_under_their_target() {
    let (env, ws) = with_local();
    commit_local(&env, &ws, "Source/a.cpp", "a2\n", "fixup! one");
    let tools = env.dir("tools");
    let keep = script(&tools, "keep.sh", ":");
    let out = editor(
        &env,
        &ws,
        &[("GIT_SEQUENCE_EDITOR", keep.as_str())],
        &["rebase", "-i", "--autosquash"],
    );
    assert!(out.status.success(), "{}", stdout(&out));
    assert_eq!(subjects(&ws), "three\ntwo\none\n");
    assert_eq!(git(&ws, &["show", "main~2:Source/a.cpp"]), "a2\n");
}

#[test]
fn a_range_with_a_published_commit_is_refused_by_name() {
    let (env, ws) = with_local();
    env.ok(&ws, "alice", &["push"]);
    commit_local(&env, &ws, "Source/a.cpp", "a9\n", "four");
    let published = git(&ws, &["rev-parse", "main~1"]).trim().to_string();
    let err = env.fails(&ws, "alice", &["rebase", "-i", "main~2"]);
    assert!(
        err.contains("already published") && err.contains(&published[..7]) && err.contains("three"),
        "{err}"
    );
    assert!(subjects(&ws).starts_with("four\n"));
    assert_eq!(read(&ws, "Source/a.cpp"), "a9\n");
}

#[test]
fn a_sheet_that_names_a_published_commit_is_refused_and_nothing_changes() {
    let (env, ws) = with_local();
    let published = git(&ws, &["rev-parse", "origin/main"]).trim().to_string();
    let before = git(&ws, &["rev-parse", "main"]);
    let out = interactive(
        &env,
        &ws,
        |i| format!("pick {published}\npick {}\n", i[0]),
        &[],
    );
    assert!(!out.status.success());
    assert!(
        stdout(&out).contains("already published"),
        "{}",
        stdout(&out)
    );
    assert_eq!(git(&ws, &["rev-parse", "main"]), before);
}

#[test]
fn plain_rebase_is_up_to_date_and_unbuilt_options_are_refused() {
    let (env, ws) = with_local();
    let out = env.ok(&ws, "alice", &["rebase"]);
    assert!(out.contains("up to date"), "{out}");
    for flag in ["--edit-todo", "--quit"] {
        let err = env.fails(&ws, "alice", &["rebase", flag]);
        assert!(err.contains("no rebase in progress"), "{err}");
    }
    for (flag, word) in [
        ("--rebase-merges", "--rebase-merges"),
        ("--root", "--root"),
        ("--fork-point", "--fork-point"),
        ("--update-refs", "--update-refs"),
    ] {
        let err = env.fails(&ws, "alice", &["rebase", flag]);
        assert!(err.contains(word) && err.contains("workspace"), "{err}");
    }
    let tools = env.dir("tools");
    for word in [
        "label onto",
        "reset onto",
        "merge topic",
        "update-ref refs/heads/x",
    ] {
        let ids = git(
            &ws,
            &["log", "--reverse", "--format=%H", "origin/main..main"],
        );
        let first = ids.lines().next().unwrap();
        let line = format!("pick {first}\n{word}\n");
        let seq = script(
            &tools,
            "seq.sh",
            &format!("cat > \"$1\" <<'EOF'\n{line}EOF"),
        );
        let out = editor(
            &env,
            &ws,
            &[("GIT_SEQUENCE_EDITOR", seq.as_str())],
            &["rebase", "-i"],
        );
        assert!(!out.status.success());
        assert!(stdout(&out).contains("not available"), "{}", stdout(&out));
    }
    assert_eq!(subjects(&ws), "three\ntwo\none\n");
}

#[test]
fn a_conflict_stops_with_markers_and_continue_skip_and_abort_conclude_it() {
    let (env, ws) = with_local();
    commit_local(&env, &ws, "Source/a.cpp", "a2\n", "four");
    let sheet = |i: &[String]| {
        format!(
            "pick {}\npick {}\npick {}\npick {}\n",
            i[3], i[0], i[1], i[2]
        )
    };
    let out = interactive(&env, &ws, sheet, &[]);
    assert!(!out.status.success());
    let err = stdout(&out);
    assert!(
        err.contains("could not apply")
            && err.contains("one")
            && err.contains("pyn rebase --continue"),
        "{err}"
    );
    assert!(read(&ws, "Source/a.cpp").contains("<<<<<<<"));
    let status = env.ok(&ws, "alice", &["status"]);
    assert!(status.contains("rebasing"), "{status}");
    let refused = env.fails(&ws, "alice", &["pull"]);
    assert!(refused.contains("not concluded"), "{refused}");
    assert!(
        env.fails(&ws, "alice", &["rebase", "--continue"])
            .contains("unmerged")
    );

    write(&ws, "Source/a.cpp", "both\n");
    env.ok(&ws, "alice", &["add", "Source/a.cpp"]);
    let err = env.fails(&ws, "alice", &["rebase", "--continue"]);
    assert!(
        err.contains("could not apply") && err.contains("one"),
        "{err}"
    );
    write(&ws, "Source/a.cpp", "both again\n");
    env.ok(&ws, "alice", &["add", "Source/a.cpp"]);
    let out = env.ok(&ws, "alice", &["rebase", "--continue"]);
    assert!(out.contains("Successfully rebased"), "{out}");
    assert_eq!(subjects(&ws), "three\ntwo\none\nfour\n");
    git(&ws, &["fsck", "--strict"]);

    let (env, ws) = with_local();
    commit_local(&env, &ws, "Source/a.cpp", "a2\n", "four");
    let out = interactive(&env, &ws, sheet, &[]);
    assert!(!out.status.success());
    env.ok(&ws, "alice", &["rebase", "--skip"]);
    assert_eq!(subjects(&ws), "three\ntwo\none\n");

    let (env, ws) = with_local();
    commit_local(&env, &ws, "Source/a.cpp", "a2\n", "four");
    let before_abort = git(&ws, &["rev-parse", "main"]);
    let out = interactive(&env, &ws, sheet, &[]);
    assert!(!out.status.success());
    let out = env.ok(&ws, "alice", &["rebase", "--abort"]);
    assert!(out.contains("given up"), "{out}");
    assert_eq!(git(&ws, &["rev-parse", "main"]), before_abort);
    assert_eq!(read(&ws, "Source/a.cpp"), "a2\n");
}

#[test]
fn a_squash_that_conflicts_concludes_with_the_combined_message() {
    let (env, ws) = with_local();
    commit_local(&env, &ws, "Source/a.cpp", "a2\n", "four");
    let out = interactive(
        &env,
        &ws,
        |i| format!("pick {}\nsquash {}\n", i[1], i[3]),
        &[],
    );
    assert!(!out.status.success(), "{}", stdout(&out));
    write(&ws, "Source/a.cpp", "merged\n");
    env.ok(&ws, "alice", &["add", "Source/a.cpp"]);
    let tools = env.dir("tools");
    let msg = script(
        &tools,
        "joined.sh",
        "grep -v '^#' \"$1\" | grep -v '^$' | tr '\\n' '+' > \"$1.new\"; mv \"$1.new\" \"$1\"",
    );
    let out = editor(
        &env,
        &ws,
        &[("GIT_EDITOR", msg.as_str())],
        &["rebase", "--continue"],
    );
    assert!(out.status.success(), "{}", stdout(&out));
    assert_eq!(subjects(&ws), "two+four+\n");
}

#[test]
fn an_exclusive_path_both_commits_changed_is_a_conflict_even_under_the_lock() {
    let (env, ws) = with_local();
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    commit_local(&env, &ws, "Content/m.umap", "map v1", "map one");
    commit_local(&env, &ws, "Content/m.umap", "map v2", "map two");
    let out = interactive(
        &env,
        &ws,
        |i| {
            format!(
                "pick {}\npick {}\npick {}\npick {}\npick {}\n",
                i[0], i[1], i[2], i[4], i[3]
            )
        },
        &[],
    );
    assert!(!out.status.success());
    let err = stdout(&out);
    assert!(
        err.contains("CONFLICT (exclusive): Content/m.umap") && err.contains("pyn lock"),
        "{err}"
    );
    env.ok(&ws, "alice", &["unlock", "Content/m.umap"]);
    let ours = ["checkout", "--theirs", "--", "Content/m.umap"];
    env.ok(&ws, "alice", &ours);
    env.ok(&ws, "alice", &["add", "Content/m.umap"]);
    let err = env.fails(&ws, "alice", &["rebase", "--continue"]);
    assert!(err.contains("pyn lock Content/m.umap"), "{err}");
    env.ok(&ws, "alice", &["lock", "Content/m.umap"]);
    let err = env.fails(&ws, "alice", &["rebase", "--continue"]);
    assert!(
        err.contains("map one"),
        "the next commit conflicts too: {err}"
    );
    env.ok(&ws, "alice", &ours);
    env.ok(&ws, "alice", &["add", "Content/m.umap"]);
    env.ok(&ws, "alice", &["rebase", "--continue"]);
    assert_eq!(read(&ws, "Content/m.umap"), "map v1");
    assert_eq!(subjects(&ws), "map one\nmap two\nthree\ntwo\none\n");
}

#[test]
fn a_new_file_the_published_policy_shares_conflicts_by_content() {
    let policy = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\"]\n";
    let (env, ws) = with_seeded(&[(".pyn/pyn.toml", policy)]);
    let path = "Source/new.cpp";
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    commit_local(&env, &ws, path, "topic\n", "topic adds it");
    env.ok(&ws, "alice", &["switch", "main"]);
    commit_local(&env, &ws, path, "main\n", "main adds it");

    let err = env.fails(&ws, "alice", &["rebase", "topic"]);
    assert!(
        err.contains(&format!("CONFLICT (content): Merge conflict in {path}\n")),
        "{err}"
    );
    assert!(
        !err.contains("exclusive") && !err.contains("pyn lock"),
        "{err}"
    );
    let marked = read(&ws, path);
    assert!(marked.contains("<<<<<<< HEAD\ntopic\n"), "{marked}");
    assert!(marked.contains("=======\nmain\n>>>>>>> "), "{marked}");

    write(&ws, path, "both\n");
    env.ok(&ws, "alice", &["add", path]);
    env.ok(&ws, "alice", &["rebase", "--continue"]);
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(read(&clone_with(&env, "third", &[]), path), "both\n");
}

#[test]
fn the_policy_file_of_the_new_base_gives_new_files_their_mode() {
    let (env, ws) = with_local();
    let (listed, unlisted) = ("Source/listed.cpp", "Source/unlisted.cpp");
    let add_both = |text: &str| {
        write(&ws, listed, text);
        write(&ws, unlisted, text);
        env.ok(&ws, "alice", &["add", listed, unlisted]);
        env.ok(&ws, "alice", &["commit", "-m", "new files"]);
    };
    let policy = format!("[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"{listed}\"]\n");
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    commit_local(&env, &ws, ".pyn/pyn.toml", &policy, "policy");
    add_both("base\n");
    env.ok(&ws, "alice", &["switch", "main"]);
    add_both("main\n");

    let err = env.fails(&ws, "alice", &["rebase", "topic"]);
    for line in [
        format!("CONFLICT (exclusive): {listed} is exclusive"),
        format!("CONFLICT (content): Merge conflict in {unlisted}\n"),
    ] {
        assert!(err.contains(&line), "{err}");
    }
}

#[test]
fn each_replayed_commit_takes_the_mode_of_a_new_file_from_the_policy_before_it() {
    let (env, ws) = with_local();
    // The initial policy shares the first two; only the policy file `main` adds after editing them shares the last.
    let (early, late) = (["Source/new.cpp", "Source/new.h"], "Content/new.obj");
    let edit_all = |text: &str| {
        for path in early.into_iter().chain([late]) {
            commit_local(&env, &ws, path, text, path);
        }
    };
    edit_all("one\ntwo\nthree\n");
    env.ok(&ws, "alice", &["switch", "-c", "topic"]);
    edit_all("ONE\ntwo\nthree\n");
    env.ok(&ws, "alice", &["switch", "main"]);
    for path in early {
        commit_local(&env, &ws, path, "one\ntwo\nTHREE\n", path);
    }
    let policy = "[meta]\ndefault = \"shared\"\n";
    commit_local(&env, &ws, ".pyn/pyn.toml", policy, "policy");
    commit_local(&env, &ws, late, "one\ntwo\nTHREE\n", late);

    env.take_requests();
    env.ok(&ws, "alice", &["rebase", "topic"]);
    let mut asked = env.take_requests();
    asked.retain(|r| r.ends_with("/policy"));
    assert_eq!(asked.len(), 1, "asked once for both commits: {asked:?}");
    for path in early.into_iter().chain([late]) {
        assert_eq!(read(&ws, path), "ONE\ntwo\nTHREE\n", "{path}");
    }
}

#[test]
fn a_policy_file_only_the_server_holds_the_content_of_is_read_from_it() {
    let (env, ws) = seeded();
    let other = clone_with(&env, "other", &["--local-store"]);
    env.server_branch(&other, "alice", "feature");
    commit_local(&env, &other, ".pyn/pyn.toml", SHARE_ALL, "share all");
    env.ok(&other, "alice", &["push"]);

    env.ok(&ws, "alice", &["fetch"]);
    commit_local(&env, &ws, NEW, "one\ntwo\nthree\n", "new file");
    commit_local(&env, &ws, NEW, "ONE\ntwo\nthree\n", "first line");
    commit_local(&env, &ws, NEW, "ONE\ntwo\nTHREE\n", "last line");
    // With the edits swapped, both sides have changed the file; no server commit lists it, and the initial policy would
    // make it exclusive.
    let swap = "sed -e '2{h;d;}' -e 3G \"$1\" > \"$1.new\" && mv \"$1.new\" \"$1\"";
    let swap = script(&env.dir("tools"), "swap.sh", swap);
    let vars = [("GIT_SEQUENCE_EDITOR", swap.as_str())];
    let out = editor(&env, &ws, &vars, &["rebase", "-i", "origin/feature"]);
    assert!(out.status.success(), "{}", stdout(&out));
    let under = env.ok(&ws, "alice", &["get", "--commit", "HEAD~1", NEW]);
    assert_eq!(under, "one\ntwo\nTHREE\n", "the edits were swapped");
    assert_eq!(read(&ws, NEW), "ONE\ntwo\nTHREE\n");
}

#[test]
fn an_unpublished_policy_does_not_share_a_file_the_new_base_has_as_exclusive() {
    let (env, ws) = exclusive_on_the_servers_feature();
    let rebase = ["rebase", "origin/feature"];
    stops_on_exclusive(&env, &ws, &rebase, (NEW, "feature\n"));
}

#[test]
fn a_new_file_the_servers_main_made_exclusive_needs_the_lock() {
    let (env, ws) = exclusive_on_the_servers_main();
    stops_on_exclusive(&env, &ws, &["rebase", "origin/main"], (NEW, "main\n"));
}

/// The push adds the file, so it needs no lock whatever policy the branch gets, new or deleted on the server.
#[test]
fn a_new_file_on_a_branch_the_server_lacks_is_rebased_without_a_lock() {
    for deleted in [false, true] {
        let (env, ws) = seeded();
        env.ok(&ws, "alice", &["switch", "-c", "topic"]);
        commit_local(&env, &ws, NEW, "topic\n", "topic adds it");
        env.ok(&ws, "alice", &["switch", "main"]);
        if deleted {
            env.server_branch(&ws, "alice", "feature");
            env.ok(&env.dir("seed"), "alice", &["branch", "-D", "feature"]);
        } else {
            env.ok(&ws, "alice", &["switch", "-c", "feature"]);
        }
        commit_local(&env, &ws, NEW, "feature\n", "feature adds it");
        env.seed("alice", ".pyn/pyn.toml", SHARE_ALL, None);

        stops_on_exclusive(&env, &ws, &["rebase", "topic"], (NEW, "topic\n"));
        env.ok(&ws, "alice", &["checkout", "--theirs", "--", NEW]);
        env.ok(&ws, "alice", &["add", NEW]);
        env.ok(&ws, "alice", &["rebase", "--continue"]);
        env.ok(
            &ws,
            "alice",
            &["push", "--set-upstream", "origin", "feature"],
        );
        let fresh = clone_with(&env, "third", &[]);
        env.ok(&fresh, "alice", &["switch", "feature"]);
        assert_eq!(read(&fresh, NEW), "feature\n", "deleted: {deleted}");
    }
}

#[test]
fn a_file_only_the_server_commit_under_the_replayed_one_lists_is_exclusive() {
    let (env, ws) = seeded();
    env.server_branch(&ws, "alice", "feature");
    env.ok(&ws, "alice", &["switch", "main"]);
    add_under_a_sharing_policy(&env, &ws, NEW);
    env.seed("alice", NEW, "one\ntwo\n", None);
    env.ok(&ws, "alice", &["switch", "feature"]);
    env.ok(&ws, "alice", &["fetch"]);
    env.ok(&ws, "alice", &["merge", "origin/main"]);
    commit_local(&env, &ws, NEW, "one\nTWO\n", "feature edits it");
    let rebase = ["rebase", "--onto", "main", "origin/main"];
    stops_on_exclusive(&env, &ws, &rebase, (NEW, "main\n"));
}

#[test]
fn staged_changes_and_an_unfetched_branch_stop_it_before_anything_changes() {
    let (env, ws) = with_local();
    write(&ws, "Source/b.cpp", "staged\n");
    env.ok(&ws, "alice", &["add", "Source/b.cpp"]);
    let err = env.fails(&ws, "alice", &["rebase", "-i"]);
    assert!(err.contains("staged changes"), "{err}");
    let err = env.fails(&ws, "alice", &["rebase", "--continue"]);
    assert!(err.contains("no rebase in progress"), "{err}");
}

fn ids(ws: &Path) -> Vec<String> {
    git(
        ws,
        &["log", "--reverse", "--format=%H", "origin/main..main"],
    )
    .lines()
    .map(str::to_string)
    .collect()
}

fn head(ws: &Path) -> String {
    git(ws, &["rev-parse", "main"]).trim().to_string()
}

#[test]
fn edit_stops_with_the_commit_made_and_continue_replays_the_rest() {
    let (env, ws) = with_local();
    let out = interactive(
        &env,
        &ws,
        |i| format!("pick {}\nedit {}\npick {}\n", i[0], i[1], i[2]),
        &[],
    );
    assert!(out.status.success(), "{}", stdout(&out));
    assert!(stdout(&out).contains("Stopped at"), "{}", stdout(&out));
    assert_eq!(subjects(&ws), "two\none\n");
    assert_eq!(read(&ws, "Source/b.cpp"), "b1\n");
    assert!(!ws.join("Source/c.cpp").exists());
    let status = env.ok(&ws, "alice", &["status"]);
    assert!(status.contains("stopped at edit"), "{status}");
    let refused = env.fails(&ws, "alice", &["pull"]);
    assert!(refused.contains("not concluded"), "{refused}");

    commit_local(&env, &ws, "Source/d.cpp", "d1\n", "extra");
    assert_eq!(subjects(&ws), "extra\ntwo\none\n");
    let out = env.ok(&ws, "alice", &["rebase", "--continue"]);
    assert!(out.contains("Successfully rebased"), "{out}");
    assert_eq!(subjects(&ws), "three\nextra\ntwo\none\n");
    assert_eq!(read(&ws, "Source/c.cpp"), "c1\n");
    assert!(!env.ok(&ws, "alice", &["status"]).contains("rebasing"));
    git(&ws, &["fsck", "--strict"]);
    env.ok(&ws, "alice", &["push"]);
}

#[test]
fn continue_at_a_stop_refuses_staged_and_uncommitted_changes() {
    let (env, ws) = with_local();
    let out = interactive(
        &env,
        &ws,
        |i| format!("edit {}\npick {}\npick {}\n", i[0], i[1], i[2]),
        &[],
    );
    assert!(out.status.success(), "{}", stdout(&out));
    write(&ws, "Source/a.cpp", "changed\n");
    let err = env.fails(&ws, "alice", &["rebase", "--continue"]);
    assert!(err.contains("uncommitted changes"), "{err}");
    env.ok(&ws, "alice", &["add", "Source/a.cpp"]);
    let err = env.fails(&ws, "alice", &["rebase", "--continue"]);
    assert!(err.contains("staged changes"), "{err}");
    env.ok(&ws, "alice", &["commit", "-m", "tweak"]);
    env.ok(&ws, "alice", &["rebase", "--continue"]);
    assert_eq!(subjects(&ws), "three\ntwo\ntweak\none\n");
}

#[test]
fn abort_at_a_stop_puts_back_the_branch_and_the_files() {
    let (env, ws) = with_local();
    let before = head(&ws);
    let out = interactive(
        &env,
        &ws,
        |i| format!("pick {}\nbreak\npick {}\npick {}\n", i[2], i[0], i[1]),
        &[],
    );
    assert!(out.status.success(), "{}", stdout(&out));
    assert_eq!(subjects(&ws), "three\n");
    write(&ws, "Source/a.cpp", "scribble\n");
    let out = env.ok(&ws, "alice", &["rebase", "--abort"]);
    assert!(out.contains("given up"), "{out}");
    assert_eq!(head(&ws), before);
    assert_eq!(read(&ws, "Source/a.cpp"), "a1\n");
    assert_eq!(read(&ws, "Source/b.cpp"), "b1\n");
    assert!(!env.ok(&ws, "alice", &["status"]).contains("rebasing"));
}

#[test]
fn abort_after_a_cut_off_replay_replaces_the_files_it_had_written() {
    let (env, ws) = with_local();
    let before = head(&ws);
    let out = interactive(
        &env,
        &ws,
        |i| format!("pick {}\nbreak\npick {}\npick {}\n", i[0], i[1], i[2]),
        &[],
    );
    assert!(out.status.success(), "{}", stdout(&out));
    // What the abort writes back, left by a run that was killed before it recorded the file.
    write(&ws, "Source/b.cpp", "b1\n");
    write(&ws, "Source/c.cpp", "c1\n");
    env.ok(&ws, "alice", &["rebase", "--abort"]);
    assert_eq!(head(&ws), before);
    assert_eq!(read(&ws, "Source/b.cpp"), "b1\n");
    assert_eq!(read(&ws, "Source/c.cpp"), "c1\n");
}

#[test]
fn break_stops_and_continue_and_skip_go_on() {
    let (env, ws) = with_local();
    let sheet = |i: &[String]| format!("pick {}\nbreak\npick {}\npick {}\n", i[0], i[1], i[2]);
    let out = interactive(&env, &ws, sheet, &[]);
    assert!(out.status.success(), "{}", stdout(&out));
    assert_eq!(subjects(&ws), "one\n");
    env.ok(&ws, "alice", &["rebase", "--continue"]);
    assert_eq!(subjects(&ws), "three\ntwo\none\n");

    let (env, ws) = with_local();
    let out = interactive(&env, &ws, sheet, &[]);
    assert!(out.status.success(), "{}", stdout(&out));
    write(&ws, "Source/a.cpp", "scribble\n");
    env.ok(&ws, "alice", &["rebase", "--skip"]);
    assert_eq!(subjects(&ws), "three\ntwo\none\n");
    assert_eq!(read(&ws, "Source/a.cpp"), "a1\n");
}

#[test]
fn exec_runs_after_each_commit_with_the_working_tree_at_that_commit() {
    let (env, ws) = with_local();
    let log = env.dir("log").join("seen");
    let line = format!("cat Source/a.cpp Source/b.cpp >> {}", log.display());
    let out = env.ok(&ws, "alice", &["rebase", "--exec", &line]);
    assert!(out.contains("Successfully rebased"), "{out}");
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        "a1\nb0\na1\nb1\na1\nb1\n"
    );
    assert_eq!(subjects(&ws), "three\ntwo\none\n");
}

#[test]
fn a_failing_exec_stops_and_continue_goes_past_it() {
    let (env, ws) = with_local();
    let before = head(&ws);
    let err = env.fails(&ws, "alice", &["rebase", "-x", "test ! -f Source/c.cpp"]);
    assert!(err.contains("execution failed"), "{err}");
    assert_eq!(head(&ws), before, "the third commit was reached");
    assert!(
        env.ok(&ws, "alice", &["status"])
            .contains("stopped at exec")
    );
    let out = env.ok(&ws, "alice", &["rebase", "--continue"]);
    assert!(out.contains("Successfully rebased"), "{out}");

    let (env, ws) = with_local();
    let err = env.fails(&ws, "alice", &["rebase", "-x", "echo x >> Source/a.cpp"]);
    assert!(err.contains("left changes"), "{err}");
    let err = env.fails(&ws, "alice", &["rebase", "--continue"]);
    assert!(err.contains("uncommitted changes"), "{err}");
    env.ok(&ws, "alice", &["checkout", "--", "Source/a.cpp"]);
    env.fails(&ws, "alice", &["rebase", "--continue"]);
    assert!(
        env.ok(&ws, "alice", &["status"])
            .contains("stopped at exec")
    );
    env.ok(&ws, "alice", &["rebase", "--abort"]);
    assert_eq!(read(&ws, "Source/a.cpp"), "a1\n");
}

#[test]
fn exec_and_break_lines_run_from_the_sheet() {
    let (env, ws) = with_local();
    let log = env.dir("log").join("seen");
    let line = format!(
        "if [ -f Source/c.cpp ]; then echo c; else echo none; fi >> {}",
        log.display()
    );
    let out = interactive(
        &env,
        &ws,
        |i| {
            format!(
                "pick {}\npick {}\nexec {line}\npick {}\nexec {line}\n",
                i[0], i[1], i[2]
            )
        },
        &[],
    );
    assert!(out.status.success(), "{}", stdout(&out));
    assert_eq!(subjects(&ws), "three\ntwo\none\n");
    let seen = std::fs::read_to_string(&log).unwrap_or_default();
    assert_eq!(seen, "none\nc\n", "the first exec ran before c.cpp existed");
}

#[test]
fn edit_todo_changes_the_commands_still_to_do() {
    let (env, ws) = with_local();
    let all = ids(&ws);
    let out = interactive(
        &env,
        &ws,
        |i| format!("pick {}\nbreak\npick {}\npick {}\n", i[0], i[1], i[2]),
        &[],
    );
    assert!(out.status.success(), "{}", stdout(&out));
    let tools = env.dir("tools");
    let seq = script(
        &tools,
        "todo.sh",
        &format!(
            "cat > \"$1\" <<'EOF'\ndrop {}\npick {}\nEOF",
            all[1], all[2]
        ),
    );
    let out = editor(
        &env,
        &ws,
        &[("GIT_SEQUENCE_EDITOR", seq.as_str())],
        &["rebase", "--edit-todo"],
    );
    assert!(out.status.success(), "{}", stdout(&out));
    env.ok(&ws, "alice", &["rebase", "--continue"]);
    assert_eq!(subjects(&ws), "three\none\n");
    assert!(!ws.join("Source/b.cpp").exists() || read(&ws, "Source/b.cpp") == "b0\n");

    let (env, ws) = with_local();
    let published = git(&ws, &["rev-parse", "origin/main"]).trim().to_string();
    let out = interactive(
        &env,
        &ws,
        |i| format!("pick {}\nbreak\npick {}\n", i[0], i[1]),
        &[],
    );
    assert!(out.status.success());
    let seq = script(
        &env.dir("tools"),
        "todo.sh",
        &format!("echo 'pick {published}' > \"$1\""),
    );
    let out = editor(
        &env,
        &ws,
        &[("GIT_SEQUENCE_EDITOR", seq.as_str())],
        &["rebase", "--edit-todo"],
    );
    assert!(!out.status.success());
    assert!(
        stdout(&out).contains("already published"),
        "{}",
        stdout(&out)
    );
}

#[test]
fn quit_forgets_the_rebase_and_leaves_the_branch_and_files() {
    let (env, ws) = with_local();
    let out = interactive(
        &env,
        &ws,
        |i| format!("pick {}\nbreak\npick {}\npick {}\n", i[0], i[1], i[2]),
        &[],
    );
    assert!(out.status.success(), "{}", stdout(&out));
    let out = env.ok(&ws, "alice", &["rebase", "--quit"]);
    assert!(out.contains("forgotten"), "{out}");
    assert_eq!(subjects(&ws), "one\n");
    assert_eq!(read(&ws, "Source/b.cpp"), "b0\n");
    assert!(!env.ok(&ws, "alice", &["status"]).contains("rebasing"));
    let err = env.fails(&ws, "alice", &["rebase", "--continue"]);
    assert!(err.contains("no rebase in progress"), "{err}");
}

/// `with_local` over a published five-line file whose first line a fourth local commit changes.
fn with_lines() -> (Env, PathBuf) {
    let (env, ws) = with_seeded(&[("Source/m.cpp", "l1\nl2\nl3\nl4\nl5\n")]);
    commit_local(&env, &ws, "Source/m.cpp", "L1\nl2\nl3\nl4\nl5\n", "top");
    (env, ws)
}

#[test]
fn autostash_puts_uncommitted_changes_aside_and_back_over_the_result() {
    let (env, ws) = with_lines();
    let drop_top = |i: &[String]| {
        format!(
            "pick {}\npick {}\npick {}\ndrop {}\n",
            i[0], i[1], i[2], i[3]
        )
    };
    write(&ws, "Source/m.cpp", "L1\nl2\nl3\nl4\nX5\n");
    let out = interactive(&env, &ws, drop_top, &[]);
    assert!(!out.status.success());
    assert!(
        stdout(&out).contains("unstaged changes"),
        "{}",
        stdout(&out)
    );
    assert_eq!(subjects(&ws), "top\nthree\ntwo\none\n");
    assert_eq!(read(&ws, "Source/m.cpp"), "L1\nl2\nl3\nl4\nX5\n");

    let out = interactive(&env, &ws, drop_top, &["--autostash"]);
    assert!(out.status.success(), "{}", stdout(&out));
    assert!(
        stdout(&out).contains("Applied autostash"),
        "{}",
        stdout(&out)
    );
    assert_eq!(subjects(&ws), "three\ntwo\none\n");
    assert_eq!(read(&ws, "Source/m.cpp"), "l1\nl2\nl3\nl4\nX5\n");
    let status = env.ok(&ws, "alice", &["status"]);
    assert!(status.contains("Source/m.cpp"), "{status}");
}

#[test]
fn autostash_conflicts_leave_markers_and_a_refusal_puts_the_changes_back() {
    let (env, ws) = with_lines();
    write(&ws, "Source/m.cpp", "Z1\nl2\nl3\nl4\nl5\n");
    let out = interactive(
        &env,
        &ws,
        |i| {
            format!(
                "pick {}\npick {}\npick {}\ndrop {}\n",
                i[0], i[1], i[2], i[3]
            )
        },
        &["--autostash"],
    );
    assert!(out.status.success(), "{}", stdout(&out));
    assert!(
        stdout(&out).contains("resulted in conflicts"),
        "{}",
        stdout(&out)
    );
    assert!(read(&ws, "Source/m.cpp").contains("<<<<<<<"));

    let (env, ws) = with_lines();
    write(&ws, "Source/m.cpp", "Z1\nl2\nl3\nl4\nl5\n");
    let published = git(&ws, &["rev-parse", "origin/main"]).trim().to_string();
    let out = interactive(
        &env,
        &ws,
        |i| format!("pick {published}\npick {}\n", i[0]),
        &["--autostash"],
    );
    assert!(!out.status.success());
    assert_eq!(read(&ws, "Source/m.cpp"), "Z1\nl2\nl3\nl4\nl5\n");
}

#[test]
fn autostash_survives_a_stop_and_returns_after_the_continue() {
    let (env, ws) = with_lines();
    write(&ws, "Source/m.cpp", "L1\nl2\nl3\nl4\nX5\n");
    let out = interactive(
        &env,
        &ws,
        |i| {
            format!(
                "pick {}\nbreak\npick {}\npick {}\ndrop {}\n",
                i[0], i[1], i[2], i[3]
            )
        },
        &["--autostash"],
    );
    assert!(out.status.success(), "{}", stdout(&out));
    assert_eq!(read(&ws, "Source/m.cpp"), "l1\nl2\nl3\nl4\nl5\n");
    let out = stdout(&env.run(&ws, "alice", &["rebase", "--continue"]));
    assert!(out.contains("Applied autostash"), "{out}");
    assert_eq!(read(&ws, "Source/m.cpp"), "l1\nl2\nl3\nl4\nX5\n");
    assert_eq!(subjects(&ws), "three\ntwo\none\n");

    let (env, ws) = with_lines();
    write(&ws, "Source/m.cpp", "L1\nl2\nl3\nl4\nX5\n");
    let out = interactive(
        &env,
        &ws,
        |i| format!("pick {}\nbreak\npick {}\n", i[0], i[1]),
        &["--autostash"],
    );
    assert!(out.status.success(), "{}", stdout(&out));
    let out = stdout(&env.run(&ws, "alice", &["rebase", "--abort"]));
    assert!(out.contains("Applied autostash"), "{out}");
    assert_eq!(read(&ws, "Source/m.cpp"), "L1\nl2\nl3\nl4\nX5\n");
    assert_eq!(subjects(&ws), "top\nthree\ntwo\none\n");
}

#[test]
fn no_ff_replays_commits_that_would_stay() {
    let (env, ws) = with_local();
    let before = ids(&ws);
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let out = env.ok(&ws, "alice", &["rebase", "--no-ff"]);
    assert!(out.contains("rebase forced"), "{out}");
    assert_eq!(subjects(&ws), "three\ntwo\none\n");
    let after = ids(&ws);
    assert!(before.iter().zip(&after).all(|(a, b)| a != b), "{after:?}");
    git(&ws, &["fsck", "--strict"]);
    let out = env.ok(&ws, "alice", &["rebase"]);
    assert!(out.contains("up to date"), "{out}");
}

#[test]
fn the_branch_argument_names_the_current_branch_or_switches_first() {
    let (env, ws) = with_local();
    let out = env.ok(&ws, "alice", &["rebase", "origin/main", "main"]);
    assert!(out.contains("up to date"), "{out}");
    env.ok(&ws, "alice", &["branch", "topic"]);
    let out = env.ok(&ws, "alice", &["rebase", "origin/main", "topic"]);
    assert!(out.contains("up to date"), "{out}");
    assert_eq!(
        env.ok(&ws, "alice", &["branch", "--show-current"]),
        "topic\n"
    );
    assert_eq!(subjects(&ws), "three\ntwo\none\n");
}

#[test]
fn an_edit_that_conflicts_stops_again_once_it_is_resolved() {
    let (env, ws) = with_local();
    commit_local(&env, &ws, "Source/a.cpp", "a2\n", "four");
    let out = interactive(
        &env,
        &ws,
        |i| {
            format!(
                "pick {}\nedit {}\npick {}\npick {}\n",
                i[3], i[0], i[1], i[2]
            )
        },
        &[],
    );
    assert!(!out.status.success());
    assert!(stdout(&out).contains("could not apply"), "{}", stdout(&out));
    write(&ws, "Source/a.cpp", "both\n");
    env.ok(&ws, "alice", &["add", "Source/a.cpp"]);
    let err = env.fails(&ws, "alice", &["rebase", "--continue"]);
    assert!(
        err.contains("could not apply") && err.contains("one"),
        "{err}"
    );
    write(&ws, "Source/a.cpp", "both again\n");
    env.ok(&ws, "alice", &["add", "Source/a.cpp"]);
    let out = env.run(&ws, "alice", &["rebase", "--continue"]);
    assert!(out.status.success(), "{}", stdout(&out));
    assert!(stdout(&out).contains("Stopped at"), "{}", stdout(&out));
    assert_eq!(subjects(&ws), "one\nfour\n");
    env.ok(&ws, "alice", &["rebase", "--continue"]);
    assert_eq!(subjects(&ws), "three\ntwo\none\nfour\n");
    git(&ws, &["fsck", "--strict"]);
}

#[test]
fn a_rebase_onto_a_server_branch_ahead_fast_forwards_like_git() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "a0\n", None);
    env.seed("alice", "Content/m.umap", "map", None);
    let source = env.source(REPO);
    let clone = |name: &str, extra: &[&str]| {
        let ws = env.dir(name);
        let mut args = vec!["clone"];
        args.extend(extra);
        args.extend([source.as_str(), ws.to_str().unwrap()]);
        env.ok(&env.dir("home"), "alice", &args);
        pyn_git::canonicalize(&ws).unwrap()
    };
    let (ws, direct) = (clone("ws", &[]), clone("direct", &["--no-local-store"]));
    env.ok(&direct, "alice", &["switch", "-c", "feature"]);
    env.ok(&direct, "alice", &["lock", "Content/m.umap"]);
    write(&direct, "Content/m.umap", "map two");
    env.ok(
        &direct,
        "alice",
        &["commit", "Content/m.umap", "-m", "feature map"],
    );
    env.ok(&ws, "alice", &["fetch"]);

    env.ok(&ws, "alice", &["rebase", "origin/feature"]);
    assert_eq!(read(&ws, "Content/m.umap"), "map two");
    assert_eq!(
        git(&ws, &["rev-parse", "main"]),
        git(&ws, &["rev-parse", "origin/feature"])
    );
    assert_eq!(env.ok(&ws, "alice", &["status", "--porcelain"]), "");
    env.ok(&ws, "alice", &["push"]);
    assert_eq!(
        git(&ws, &["rev-parse", "origin/main"]),
        git(&ws, &["rev-parse", "origin/feature"])
    );
}

const M_EDITED: &str = "L1\nl2\nl3\nl4\nX5\n";

/// What the branch, the files and the staged changes are, to compare before and after a refusal.
fn picture(env: &Env, ws: &Path) -> (String, String, String) {
    (
        head(ws),
        read(ws, "Source/m.cpp"),
        env.ok(ws, "alice", &["--json", "status"]),
    )
}

#[test]
fn uncommitted_changes_stop_a_rebase_before_anything_moves() {
    let (env, ws) = with_lines();
    env.ok(&ws, "alice", &["branch", "topic"]);
    // Up to date, forced, with a sheet, with a command and of another branch.
    let commands = [
        &["rebase"][..],
        &["rebase", "--no-ff"],
        &["rebase", "-x", "false"],
        &["rebase", "--onto", "origin/main", "HEAD~1"],
        &["rebase", "origin/main", "topic"],
        &["pull", "--rebase"],
    ];
    let refused = |words: &[&str]| {
        let before = picture(&env, &ws);
        for args in commands {
            let err = env.fails(&ws, "alice", args);
            for word in words {
                assert!(err.contains(word), "{args:?}: {err}");
            }
            assert!(
                err.contains("--autostash") && err.contains("stash them"),
                "{err}"
            );
            assert_eq!(picture(&env, &ws), before, "{args:?}");
            assert_eq!(
                env.ok(&ws, "alice", &["branch", "--show-current"]),
                "main\n"
            );
        }
    };
    write(&ws, "Source/m.cpp", M_EDITED);
    refused(&["unstaged"]);
    env.ok(&ws, "alice", &["add", "Source/m.cpp"]);
    refused(&["staged changes"]);
    write(&ws, "Source/m.cpp", "both\n");
    refused(&["unstaged", "staged changes"]);
    env.ok(&ws, "alice", &["restore", "--staged", "Source/m.cpp"]);
    write(&ws, "Source/m.cpp", "L1\nl2\nl3\nl4\nl5\n");
    std::fs::remove_file(ws.join("Source/b.cpp")).unwrap();
    for args in commands {
        env.fails(&ws, "alice", args);
        assert!(!ws.join("Source/b.cpp").exists(), "{args:?}");
    }
    write(&ws, "Source/b.cpp", "b1\n");
    // A file the repository does not know is no reason to refuse.
    write(&ws, "notes.txt", "mine\n");
    env.ok(&ws, "alice", &["rebase", "--no-ff"]);
    env.ok(&ws, "alice", &["pull", "--rebase"]);
    assert_eq!(read(&ws, "notes.txt"), "mine\n");
}

#[test]
fn edits_made_before_a_rebase_survive_a_failed_command_and_its_skip_or_abort() {
    for end in ["--skip", "--abort"] {
        // A file no commit changes, so that no replayed commit is in the way of the edit.
        let (env, ws) = with_seeded(&[("Source/k.cpp", "k\n")]);
        write(&ws, "Source/k.cpp", "edited\n");
        let out = env.run(&ws, "alice", &["rebase", "-x", "false"]);
        assert!(!out.status.success());
        env.run(&ws, "alice", &["rebase", end]);
        assert_eq!(read(&ws, "Source/k.cpp"), "edited\n", "{end}");

        let out = env.run(&ws, "alice", &["rebase", "--autostash", "-x", "false"]);
        assert!(!out.status.success());
        assert_eq!(read(&ws, "Source/k.cpp"), "k\n", "put aside");
        for _ in 0..3 {
            env.run(&ws, "alice", &["rebase", end]);
        }
        assert_eq!(read(&ws, "Source/k.cpp"), "edited\n", "{end}");
        assert_eq!(subjects(&ws), "three\ntwo\none\n");
    }
}

#[test]
fn an_autostash_is_on_disk_while_the_editor_is_open() {
    let (env, ws) = with_lines();
    write(&ws, "Source/m.cpp", M_EDITED);
    let tools = env.dir("tools");
    let marker = tools.join("open");
    let slow = script(
        &tools,
        "slow.sh",
        &format!("touch '{}'; sleep 5", marker.display()),
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_pyn"))
        .args(["rebase", "-i", "--autostash"])
        .current_dir(&ws)
        .env("PYN_SERVER", &env.url)
        .env("PYN_USER", "alice")
        .env("PYN_CONFIG_DIR", env.dir("empty"))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_SEQUENCE_EDITOR", &slow)
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    while !marker.exists() {
        assert!(child.try_wait().unwrap().is_none(), "it ended early");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    assert_ne!(read(&ws, "Source/m.cpp"), M_EDITED);

    // Nothing that could bury the changes runs before they are back.
    for args in [
        &["rebase", "--autostash"][..],
        &["pull"],
        &["switch", "-c", "x"],
    ] {
        let err = env.fails(&ws, "alice", args);
        assert!(err.contains("pyn rebase --abort"), "{args:?}: {err}");
    }
    assert!(env.ok(&ws, "alice", &["status"]).contains("rebase --abort"));
    env.ok(&ws, "alice", &["rebase", "--abort"]);
    assert_eq!(read(&ws, "Source/m.cpp"), M_EDITED);
    assert_eq!(subjects(&ws), "top\nthree\ntwo\none\n");
    env.ok(&ws, "alice", &["switch", "-c", "x"]);
}

/// The content of `path` in the newest stash, which must be the only one.
fn stashed(env: &Env, ws: &Path, path: &str) -> String {
    let listed = env.ok(ws, "alice", &["stash", "list"]);
    assert_eq!(listed, "stash@{0}: autostash\n");
    git(ws, &["show", &format!("stash@{{0}}:{path}")])
}

#[test]
fn an_autostash_that_does_not_apply_is_kept_as_a_stash() {
    let (env, ws) = with_lines();
    let edited = "Z1\nl2\nl3\nl4\nl5\n";
    write(&ws, "Source/m.cpp", edited);
    let args = ["rebase", "--autostash", "--onto", "HEAD~1", "HEAD"];
    let out = env.run(&ws, "alice", &args);
    assert!(out.status.success(), "{}", stdout(&out));
    assert!(read(&ws, "Source/m.cpp").contains("<<<<<<<"));
    assert_eq!(stashed(&env, &ws, "Source/m.cpp"), edited);
    env.ok(&ws, "alice", &["reset", "--hard", "--yes"]);
    env.ok(&ws, "alice", &["stash", "branch", "there"]);
    assert_eq!(read(&ws, "Source/m.cpp"), edited);
    assert_eq!(env.ok(&ws, "alice", &["stash", "list"]), "");
}

#[test]
fn an_autostash_holds_staged_new_and_deleted_files_and_the_setting_turns_it_on() {
    let (env, ws) = with_lines();
    let config = env.dir("git").join("config");
    std::fs::write(&config, "[rebase]\n\tautoStash = true\n").unwrap();
    let vars = [("GIT_CONFIG_GLOBAL", config.to_str().unwrap())];
    write(&ws, "Source/m.cpp", M_EDITED);
    write(&ws, "Source/new.cpp", "new\n");
    env.ok(&ws, "alice", &["add", "Source/m.cpp", "Source/new.cpp"]);
    std::fs::remove_file(ws.join("Source/b.cpp")).unwrap();
    let same = || {
        assert_eq!(read(&ws, "Source/m.cpp"), M_EDITED);
        assert_eq!(read(&ws, "Source/new.cpp"), "new\n");
        assert!(!ws.join("Source/b.cpp").exists());
        let status = env.ok(&ws, "alice", &["status"]);
        for path in ["Source/m.cpp", "Source/new.cpp", "Source/b.cpp"] {
            assert!(status.contains(path), "{path}: {status}");
        }
    };
    for args in [&["rebase", "--no-ff"][..], &["pull", "--rebase"]] {
        let out = env.run_with_vars(&ws, "alice", args, "UTC", &vars);
        assert!(out.status.success(), "{args:?}: {}", stdout(&out));
        same();
        let off: Vec<&str> = args.iter().copied().chain(["--no-autostash"]).collect();
        let out = env.run_with_vars(&ws, "alice", &off, "UTC", &vars);
        assert!(!out.status.success(), "{off:?}");
        same();
    }
}

#[test]
fn quit_keeps_the_autostash_as_a_stash_and_leaves_the_files() {
    let (env, ws) = with_lines();
    write(&ws, "Source/m.cpp", M_EDITED);
    env.run(&ws, "alice", &["rebase", "--autostash", "-x", "false"]);
    let held = read(&ws, "Source/m.cpp");
    env.ok(&ws, "alice", &["rebase", "--quit"]);
    assert_eq!(read(&ws, "Source/m.cpp"), held);
    assert_eq!(stashed(&env, &ws, "Source/m.cpp"), M_EDITED);
}

#[test]
fn a_rebase_stopped_on_a_conflict_does_not_continue_over_unstaged_edits() {
    let (env, ws) = with_lines();
    commit_local(&env, &ws, "Source/m.cpp", "T1\nl2\nl3\nl4\nl5\n", "again");
    env.run(&ws, "alice", &["rebase", "--onto", "HEAD~2", "HEAD~1"]);
    assert!(read(&ws, "Source/m.cpp").contains("<<<<<<<"));
    write(&ws, "Source/m.cpp", "done\nl2\nl3\nl4\nl5\n");
    env.ok(&ws, "alice", &["add", "Source/m.cpp"]);
    write(&ws, "Source/a.cpp", "stray\n");
    for args in [&["rebase", "--continue"][..], &["commit", "-m", "x"]] {
        let err = env.fails(&ws, "alice", args);
        assert!(err.contains("Source/a.cpp"), "{err}");
        assert_eq!(read(&ws, "Source/a.cpp"), "stray\n");
    }
    env.ok(&ws, "alice", &["rebase", "--abort"]);
    assert_eq!(read(&ws, "Source/a.cpp"), "a1\n", "as in git");
    assert_eq!(subjects(&ws), "again\ntop\nthree\ntwo\none\n");
}

#[test]
fn an_autostash_goes_along_to_the_branch_named() {
    let (env, ws) = with_seeded(&[("Source/k.cpp", "k\n")]);
    env.ok(&ws, "alice", &["switch", "-c", "topic", "HEAD~1"]);
    commit_local(&env, &ws, "Source/t.cpp", "t\n", "topic");
    env.ok(&ws, "alice", &["switch", "main"]);
    write(&ws, "Source/k.cpp", "edited\n");
    env.ok(&ws, "alice", &["rebase", "--autostash", "main", "topic"]);
    assert_eq!(
        env.ok(&ws, "alice", &["branch", "--show-current"]),
        "topic\n"
    );
    assert_eq!(
        git(&ws, &["log", "--format=%s", "-2", "topic"]),
        "topic\nthree\n"
    );
    assert_eq!(read(&ws, "Source/k.cpp"), "edited\n");
    // A branch that is not there leaves everything as it was.
    env.fails(&ws, "alice", &["rebase", "--autostash", "main", "nosuch"]);
    assert_eq!(read(&ws, "Source/k.cpp"), "edited\n");
    assert_eq!(
        env.ok(&ws, "alice", &["branch", "--show-current"]),
        "topic\n"
    );
    env.ok(&ws, "alice", &["switch", "main"]);
}

#[test]
fn a_staged_new_file_missing_from_the_folder_comes_back_staged() {
    let (env, ws) = with_local();
    write(&ws, "Source/z.cpp", "only copy\n");
    env.ok(&ws, "alice", &["add", "Source/z.cpp"]);
    std::fs::remove_file(ws.join("Source/z.cpp")).unwrap();
    env.ok(&ws, "alice", &["rebase", "--autostash", "--no-ff"]);
    assert_eq!(read(&ws, "Source/z.cpp"), "only copy\n");
    env.ok(&ws, "alice", &["commit", "-m", "z"]);
    assert_eq!(git(&ws, &["show", "main:Source/z.cpp"]), "only copy\n");
}

#[test]
fn a_link_both_sides_changed_gets_no_markers() {
    use std::os::unix::fs::symlink;
    let (env, ws) = with_local();
    let link = ws.join("link");
    let point = |to: &str| {
        let _ = std::fs::remove_file(&link);
        symlink(to, &link).unwrap();
    };
    for (to, message) in [("one", "link"), ("two", "moved")] {
        point(to);
        env.ok(&ws, "alice", &["add", "link"]);
        env.ok(&ws, "alice", &["commit", "-m", message]);
    }
    point("mine");
    let args = ["rebase", "--autostash", "--onto", "HEAD~1", "HEAD"];
    env.ok(&ws, "alice", &args);
    let target = std::fs::read_link(&link).unwrap();
    assert_eq!(target, Path::new("one"), "the other side, as in git");
    assert_eq!(stashed(&env, &ws, "link"), "mine");
    // Nothing is left to finish.
    env.fails(&ws, "alice", &["rebase", "--abort"]);
    env.ok(&ws, "alice", &["switch", "-c", "free"]);
}

#[test]
fn a_new_file_below_what_is_now_a_file_stays_in_the_stash() {
    let (env, ws) = with_local();
    commit_local(&env, &ws, "docs", "a file\n", "docs is a file");
    env.ok(&ws, "alice", &["rm", "docs"]);
    env.ok(&ws, "alice", &["commit", "-m", "no docs"]);
    commit_local(&env, &ws, "docs/old.txt", "old\n", "docs is a folder");
    write(&ws, "docs/new.txt", "new\n");
    env.ok(&ws, "alice", &["add", "docs/new.txt"]);
    let args = ["rebase", "--autostash", "--onto", "HEAD~2", "HEAD"];
    env.ok(&ws, "alice", &args);
    assert_eq!(read(&ws, "docs"), "a file\n");
    assert_eq!(stashed(&env, &ws, "docs/new.txt"), "new\n");
    env.ok(&ws, "alice", &["switch", "-c", "free"]);
}

#[test]
fn a_folder_replaced_by_a_file_is_put_aside_and_back() {
    let (env, ws) = with_local();
    commit_local(&env, &ws, "docs/old.txt", "old\n", "docs");
    std::fs::remove_dir_all(ws.join("docs")).unwrap();
    write(&ws, "docs", "now a file\n");
    env.ok(&ws, "alice", &["add", "-A"]);
    env.ok(&ws, "alice", &["rebase", "--autostash", "--no-ff"]);
    assert_eq!(read(&ws, "docs"), "now a file\n");
}

#[test]
fn changes_put_aside_by_an_older_pyn_come_back() {
    for end in ["--abort", "--continue"] {
        let (env, ws) = with_lines();
        write(&ws, "Source/m.cpp", M_EDITED);
        env.run(&ws, "alice", &["rebase", "--autostash", "-x", "false"]);
        // As an older version recorded them: in the merge record alone, with a content id for each side.
        let state = ws.join(".pyn/local_only/state");
        let id = std::fs::read_to_string(state.join("autostash")).unwrap();
        std::fs::remove_file(state.join("autostash")).unwrap();
        let blob = |rev: &str| {
            let spec = format!("{}{rev}:Source/m.cpp", id.trim());
            git(&ws, &["rev-parse", &spec]).trim().to_string()
        };
        let side = |id: String| format!("{{ id = \"{id}\", mode = \"100644\" }}");
        let record = state.join("merge.toml");
        let mut text = std::fs::read_to_string(&record).unwrap();
        text.push_str(&format!(
            "\n[local.autostash.\"Source/m.cpp\"]\nbase = {}\nstash = {}\n",
            side(blob("^")),
            side(blob("")),
        ));
        std::fs::write(&record, text).unwrap();
        let mut said = String::new();
        for _ in 0..5 {
            said.push_str(&stdout(&env.run(&ws, "alice", &["rebase", end])));
        }
        assert_eq!(read(&ws, "Source/m.cpp"), M_EDITED, "{end}: {said}");
        assert_eq!(subjects(&ws), "top\nthree\ntwo\none\n", "{end}");
    }
}

#[test]
fn what_cannot_be_put_back_can_still_be_kept() {
    let (env, ws) = with_lines();
    write(&ws, "Source/m.cpp", M_EDITED);
    env.run(&ws, "alice", &["rebase", "--autostash", "-x", "false"]);
    std::fs::remove_file(ws.join(".pyn/local_only/state/merge.toml")).unwrap();
    write(&ws, "Source/m.cpp", "since\n");
    let err = env.fails(&ws, "alice", &["rebase", "--abort"]);
    assert!(
        err.contains("Source/m.cpp") && err.contains("--quit"),
        "{err}"
    );
    assert_eq!(read(&ws, "Source/m.cpp"), "since\n");
    env.ok(&ws, "alice", &["rebase", "--quit"]);
    assert_eq!(read(&ws, "Source/m.cpp"), "since\n");
    assert_eq!(stashed(&env, &ws, "Source/m.cpp"), M_EDITED);
    env.ok(&ws, "alice", &["switch", "-c", "free"]);
}

fn set_mode(path: &Path, mode: u32) {
    let perms = std::os::unix::fs::PermissionsExt::from_mode(mode);
    std::fs::set_permissions(path, perms).unwrap();
}

#[test]
fn an_autostashed_mode_change_stays_an_uncommitted_change() {
    let (env, ws) = with_seeded(&[("run.sh", "true\n")]);
    set_mode(&ws.join("run.sh"), 0o755);
    for args in [
        &["rebase", "--autostash", "--no-ff", "HEAD~1"][..],
        &["pull", "--rebase", "--autostash"],
    ] {
        env.ok(&ws, "alice", args);
        let status = env.ok(&ws, "alice", &["status"]);
        assert!(status.contains("run.sh"), "{args:?}: {status}");
    }
    env.ok(&ws, "alice", &["commit", "-am", "executable"]);
    let tree = git(&ws, &["ls-tree", "main", "run.sh"]);
    assert!(tree.starts_with("100755"), "{tree}");
}

#[test]
fn changes_that_cannot_be_put_aside_leave_no_rebase_behind() {
    use std::os::unix::fs::symlink;
    let (env, ws) = with_seeded(&[("docs/f.txt", "f\n")]);
    let refused = || {
        env.fails(&ws, "alice", &["rebase", "--autostash", "HEAD~1"]);
        env.fails(&ws, "alice", &["pull", "--rebase", "--autostash"]);
        let status = env.ok(&ws, "alice", &["status"]);
        assert!(!status.contains("interrupted"), "{status}");
        env.ok(&ws, "alice", &["fetch"]);
    };
    // A folder that holds an untracked file, where a tracked file was.
    std::fs::remove_file(ws.join("Source/a.cpp")).unwrap();
    write(&ws, "Source/a.cpp/mine.txt", "mine\n");
    refused();
    assert_eq!(read(&ws, "Source/a.cpp/mine.txt"), "mine\n");
    std::fs::remove_dir_all(ws.join("Source/a.cpp")).unwrap();
    write(&ws, "Source/a.cpp", "a1\n");
    // A link to another folder, where a tracked folder was.
    write(&ws, "other/f.txt", "other\n");
    std::fs::remove_dir_all(ws.join("docs")).unwrap();
    symlink("other", ws.join("docs")).unwrap();
    refused();
    assert_eq!(read(&ws, "other/f.txt"), "other\n");
    assert!(ws.join("docs").is_symlink());
}

#[test]
fn changes_left_aside_by_a_failure_are_named_in_its_error() {
    let (env, ws) = with_seeded(&[("a.txt", "a\n"), ("shut/b.txt", "b\n")]);
    let shut = ws.join("shut");
    let edited = || (read(&ws, "a.txt"), read(&ws, "shut/b.txt"));
    let want = ("A\n".to_string(), "B\n".to_string());
    write(&ws, "a.txt", "A\n");
    write(&ws, "shut/b.txt", "B\n");
    let says_so = |out: &std::process::Output| {
        let said = stdout(out);
        assert!(!out.status.success(), "{said}");
        assert!(said.contains("still put aside"), "{said}");
        assert!(
            said.contains("--abort") && said.contains("--quit"),
            "{said}"
        );
        set_mode(&shut, 0o755);
        env.ok(&ws, "alice", &["rebase", "--abort"]);
        assert_eq!(edited(), want);
    };

    // Half way through putting them aside, what already went is put back at once.
    set_mode(&shut, 0o555);
    let out = env.run(&ws, "alice", &["rebase", "--autostash", "HEAD~1"]);
    set_mode(&shut, 0o755);
    let said = stdout(&out);
    assert!(
        !out.status.success() && said.contains("shut/b.txt"),
        "{said}"
    );
    assert_eq!(edited(), want);
    assert!(!said.contains("still put aside"), "{said}");
    env.fails(&ws, "alice", &["rebase", "--abort"]);

    // The rebase fails, and then so does putting them back.
    let body = format!("chmod 555 '{}'; exit 1", shut.display());
    let shuts = script(&env.dir("tools"), "shuts.sh", &body);
    let vars = [("GIT_SEQUENCE_EDITOR", shuts.as_str())];
    says_so(&editor(&env, &ws, &vars, &["rebase", "-i", "--autostash"]));
}

#[test]
fn the_record_of_the_files_is_replaced_whole_and_never_cut_short() {
    let (env, ws) = with_seeded(&[("a.txt", "a\n")]);
    let record = ws.join(".pyn").join("local_only").join("state");
    let record = record.join("files.toml");
    let before = std::fs::read_to_string(&record).unwrap();
    let kept = ws.join("kept.toml");
    std::fs::hard_link(&record, &kept).unwrap();
    commit_local(&env, &ws, "a.txt", "b\n", "b");
    assert_ne!(std::fs::read_to_string(&record).unwrap(), before);
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), before);
}
