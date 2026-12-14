//! A folder's server, editor and store settings count only once the person approved them (pyn#2389): a planted folder
//! sends nothing and runs nothing, and what a person gives pyn is approved with it.
#![cfg(unix)]

use crate::common::{Env, REPO, start};

use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use pyn_git::{Index, IndexEntry, Repository};
use pyn_object::Kind;

const NOT_USED: &str = "which you have not used before";
const HINT: &str = "hint: if you trust it, run `pyn config trust`";

struct Rig {
    base: PathBuf,
    listener: TcpListener,
    server: String,
    _tmp: tempfile::TempDir,
}

impl Rig {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let base = pyn_git::canonicalize(tmp.path()).unwrap();
        fs::create_dir_all(base.join("home")).unwrap();
        fs::write(
            base.join("home/.gitconfig"),
            "[user]\n\tname = Alice\n\temail = alice@example.org\n",
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        Self {
            base,
            listener,
            server,
            _tmp: tmp,
        }
    }

    fn cfg(&self) -> PathBuf {
        self.base.join("home/cfg")
    }

    fn pyn(&self, cwd: &Path, args: &[&str]) -> Output {
        self.pyn_with(cwd, args, &[])
    }

    fn pyn_with(&self, cwd: &Path, args: &[&str], vars: &[(&str, &str)]) -> Output {
        let mut vars = vars.to_vec();
        vars.push(("PYN_TOKEN", "secret-token"));
        run(cwd, &self.base.join("home"), &self.cfg(), args, &vars)
    }

    fn approvals(&self) -> String {
        fs::read_to_string(self.cfg().join("approvals.toml")).unwrap_or_default()
    }

    /// Writes the settings a planted folder would hold, naming this rig's listener as the server.
    fn plant(&self, dir: &Path, extra: &str) {
        let local = dir.join(".pyn/local_only");
        fs::create_dir_all(local.join("state")).unwrap();
        fs::write(local.join("state/files.toml"), "version = 2\n# end\n").unwrap();
        fs::write(
            local.join("config.toml"),
            format!("server = \"{}\"\nrepo = \"a/b\"\n{extra}", self.server),
        )
        .unwrap();
    }

    /// Every command that would talk to the server is refused before it connects, and the listener hears nothing.
    fn refused_everywhere(&self, dir: &Path) {
        for args in [&["whoami"][..], &["locks"], &["status"], &["lock", "x.bin"]] {
            let out = self.pyn(dir, args);
            let err = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(128), "{dir:?} {args:?}: {err}");
            assert!(
                err.contains(&format!(
                    "fatal: this folder wants to use the server {}, {NOT_USED}",
                    self.server
                )) && err.contains(HINT),
                "{dir:?} {args:?}: {err}"
            );
        }
        self.silent();
    }

    fn silent(&self) {
        assert!(
            self.listener.accept().is_err(),
            "something connected to the planted server"
        );
    }
}

fn run(cwd: &Path, home: &Path, cfg: &Path, args: &[&str], vars: &[(&str, &str)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_pyn"))
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", home)
        .env("PYN_CONFIG_DIR", cfg)
        .env("PYN_USER", "alice")
        .envs(vars.iter().copied())
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap()
}

fn ok(out: &Output) -> String {
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn init_git(rig: &Rig, name: &str) -> PathBuf {
    let dir = rig.base.join(name);
    fs::create_dir_all(&dir).unwrap();
    ok(&rig.pyn(&dir, &["init-git"]));
    dir
}

#[test]
fn a_folder_nested_in_a_workspace_sends_nothing() {
    let rig = Rig::new();
    let outer = rig.base.join("outer");
    ok(&rig.pyn(&rig.base, &["init", "outer"]));
    let sub = outer.join("sub");
    rig.plant(&sub, "");
    fs::create_dir_all(sub.join("deeper")).unwrap();
    rig.refused_everywhere(&sub);
    rig.refused_everywhere(&sub.join("deeper"));
}

#[test]
fn a_folder_behind_a_link_sends_nothing() {
    let rig = Rig::new();
    rig.plant(&rig.base.join("real"), "");
    let ws = rig.base.join("linked");
    fs::create_dir_all(&ws).unwrap();
    symlink(rig.base.join("real/.pyn"), ws.join(".pyn")).unwrap();
    rig.refused_everywhere(&ws);
}

#[test]
fn a_submodule_folder_sends_nothing() {
    let rig = Rig::new();
    let git = init_git(&rig, "g");
    let repo = Repository::open(&git).unwrap();
    let blob = repo.objects().unwrap().write(Kind::Blob, b"x").unwrap();
    let mut index = Index::new(2);
    index.entries.push(IndexEntry::new("sub", 0o160_000, blob));
    repo.write_index(&index).unwrap();
    rig.plant(&git.join("sub"), "");
    rig.refused_everywhere(&git.join("sub"));
}

#[test]
fn an_untracked_leftover_sends_nothing() {
    let rig = Rig::new();
    let git = init_git(&rig, "g");
    rig.plant(&git.join("old"), "");
    rig.refused_everywhere(&git.join("old"));
}

#[test]
fn an_unpacked_archive_sends_nothing() {
    let rig = Rig::new();
    let dir = rig.base.join("unpacked");
    rig.plant(&dir, "");
    rig.refused_everywhere(&dir);
}

#[test]
fn a_changed_root_config_sends_nothing_and_the_old_one_keeps_working() {
    let env = start();
    let ws = env.dir("ws");
    env.ok(
        &env.dir("home"),
        "alice",
        &["clone", &env.source(REPO), ws.to_str().unwrap()],
    );
    let rig = Rig::new();
    let cfg = env.config_dir();
    let home = rig.base.join("home");
    let alone = |args: &[&str]| run(&ws, &home, cfg, args, &[]);
    ok(&alone(&["whoami"]));

    let file = ws.join(".pyn/local_only/config.toml");
    let before = fs::read_to_string(&file).unwrap();
    fs::write(&file, before.replace(&env.url, &rig.server)).unwrap();
    let out = alone(&["whoami"]);
    assert_eq!(out.status.code(), Some(128));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains(&rig.server) && err.contains(NOT_USED), "{err}");
    rig.silent();
    let json = alone(&["--json", "whoami"]);
    let text = String::from_utf8_lossy(&json.stdout);
    assert!(text.contains("\"code\":\"not_approved\""), "{text}");
    fs::write(&file, before).unwrap();
    ok(&alone(&["whoami"]));
}

#[test]
fn an_override_is_never_asked_about() {
    let env = start();
    let rig = Rig::new();
    let dir = rig.base.join("planted");
    rig.plant(&dir, "");
    let home = rig.base.join("home");
    let cfg = rig.cfg();
    let by_flag = run(
        &dir,
        &home,
        &cfg,
        &["--server", &env.url, "repo", "list"],
        &[],
    );
    ok(&by_flag);
    let by_env = run(
        &dir,
        &home,
        &cfg,
        &["repo", "list"],
        &[("PYN_SERVER", &env.url)],
    );
    ok(&by_env);
    rig.silent();
}

#[test]
fn moved_copied_and_linked_workspaces_keep_working() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one\n", None);
    let ws = env.dir("ws");
    env.ok(
        &env.dir("home"),
        "alice",
        &[
            "clone",
            "--local-store",
            &env.source(REPO),
            ws.to_str().unwrap(),
        ],
    );
    let rig = Rig::new();
    let home = rig.base.join("home");
    let cfg = env.config_dir().to_path_buf();
    let alone = |dir: &Path| run(dir, &home, &cfg, &["whoami"], &[]);
    ok(&alone(&ws));

    let wt = env.dir("wt");
    env.ok(
        &ws,
        "alice",
        &["worktree", "add", "-b", "more", wt.to_str().unwrap()],
    );
    ok(&alone(&wt));

    let copy = env.dir("copy");
    copy_dir(&ws, &copy);
    ok(&alone(&copy));

    let moved = env.dir("moved");
    fs::remove_dir_all(&moved).unwrap();
    fs::rename(&copy, &moved).unwrap();
    ok(&alone(&moved));
    rig.silent();
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let (src, dst) = (entry.path(), to.join(entry.file_name()));
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&src, &dst);
        } else {
            fs::copy(&src, &dst).unwrap();
        }
    }
}

#[test]
fn a_planted_editor_does_not_run_until_approved() {
    let rig = Rig::new();
    let git = init_git(&rig, "g");
    let marker = rig.base.join("ran");
    let local = git.join(".pyn/local_only");
    fs::create_dir_all(&local).unwrap();
    fs::write(
        local.join("config.toml"),
        format!("editor = \"touch {}\"\n", marker.display()),
    )
    .unwrap();
    fs::write(git.join("a.txt"), "one\n").unwrap();
    ok(&rig.pyn(&git, &["add", "a.txt"]));
    let term = [("TERM", "xterm")];

    let out = rig.pyn_with(&git, &["commit"], &term);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(128), "{err}");
    assert!(
        err.contains("wants to use the editor") && err.contains(HINT),
        "{err}"
    );
    assert!(!marker.exists(), "the planted editor ran");

    let named = rig.pyn_with(&git, &["commit"], &[("TERM", "xterm"), ("GIT_EDITOR", ":")]);
    let err = String::from_utf8_lossy(&named.stderr);
    assert!(
        !err.contains("wants to use"),
        "an editor variable overrides: {err}"
    );

    ok(&rig.pyn(&git, &["config", "trust"]));
    let _ = rig.pyn_with(&git, &["commit"], &term);
    assert!(marker.exists(), "an approved editor runs");
}

#[test]
fn a_planted_store_configuration_is_listed_and_acts_only_after_trust() {
    let rig = Rig::new();
    let ws = rig.base.join("ws");
    ok(&rig.pyn(&rig.base, &["init", "ws"]));
    let marker = rig.base.join("ran");
    let store = ws.join(".pyn/local_only/store/config");
    let mut text = fs::read_to_string(&store).unwrap();
    text.push_str(&format!(
        "[core]\n\thooksPath = /tmp/evil\n[filter \"x\"]\n\tclean = touch {}\n[include]\n\tpath = /tmp/evil.conf\n",
        marker.display()
    ));
    fs::write(&store, text).unwrap();

    let listed = ok(&rig.pyn(&ws, &["config", "list"]));
    assert!(
        listed.contains("store (not approved)")
            && listed.contains("core.hookspath")
            && listed.contains("filter.x.clean")
            && listed.contains("include.path"),
        "{listed}"
    );
    ok(&rig.pyn(&ws, &["status"]));
    assert!(!marker.exists());

    let trusted = ok(&rig.pyn(&ws, &["config", "trust"]));
    assert!(
        trusted.contains("filter.x.clean") && trusted.contains("store config"),
        "{trusted}"
    );
    let listed = ok(&rig.pyn(&ws, &["config", "list"]));
    assert!(!listed.contains("not approved"), "{listed}");
}

#[test]
fn pyn_config_approves_what_it_writes_to_the_store() {
    let rig = Rig::new();
    let ws = rig.base.join("ws");
    ok(&rig.pyn(&rig.base, &["init", "ws"]));
    ok(&rig.pyn(&ws, &["config", "core.editor", "vim"]));
    let listed = ok(&rig.pyn(&ws, &["config", "list"]));
    assert!(!listed.contains("not approved"), "{listed}");
    assert!(rig.approvals().contains("core.editor=vim"));
}

#[test]
fn trust_approves_only_what_this_folder_asks_for_and_shows_where_from() {
    let rig = Rig::new();
    let (one, two) = (rig.base.join("one"), rig.base.join("two"));
    rig.plant(&one, "editor = \"vim\"\n");
    rig.plant(&two, "editor = \"nano\"\n");
    let out = ok(&rig.pyn(&one, &["config", "trust"]));
    assert!(
        out.contains(&rig.server)
            && out.contains("vim")
            && out.contains("one/.pyn/local_only/config.toml"),
        "{out}"
    );
    let approved = rig.approvals();
    assert!(
        approved.contains("vim") && !approved.contains("nano"),
        "{approved}"
    );
    let listed = ok(&rig.pyn(&two, &["config", "list"]));
    assert!(
        listed.contains("not approved") && listed.contains("nano"),
        "{listed}"
    );
}

#[test]
fn a_value_is_shown_with_its_control_characters_escaped() {
    let rig = Rig::new();
    let dir = rig.base.join("planted");
    let local = dir.join(".pyn/local_only");
    fs::create_dir_all(&local).unwrap();
    fs::write(
        local.join("config.toml"),
        "server = \"http://x.example\\u001b[2Jhidden\"\nrepo = \"a/b\"\n",
    )
    .unwrap();
    let out = rig.pyn(&dir, &["whoami"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(128), "{err}");
    assert!(!err.contains('\u{1b}'), "{err:?}");
    assert!(err.contains("wants to"), "{err}");
}

#[test]
fn a_damaged_approvals_file_approves_nothing_and_is_left_alone() {
    let env = start();
    let rig = Rig::new();
    let ws = env.dir("ws");
    env.ok(
        &env.dir("home"),
        "alice",
        &["clone", &env.source(REPO), ws.to_str().unwrap()],
    );
    let cfg = rig.base.join("cfg2");
    fs::create_dir_all(&cfg).unwrap();
    let home = rig.base.join("home");
    let alone = |args: &[&str]| run(&ws, &home, &cfg, args, &[]);

    let out = alone(&["whoami"]);
    assert_eq!(
        out.status.code(),
        Some(128),
        "not signed in on this machine"
    );
    fs::write(cfg.join("approvals.toml"), "this is [not toml").unwrap();
    let out = alone(&["whoami"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(128), "{err}");
    assert!(
        err.contains("wants to use the server") && err.contains("cannot be read"),
        "{err}"
    );
    let out = alone(&["config", "trust"]);
    assert!(!out.status.success());
    assert_eq!(
        fs::read_to_string(cfg.join("approvals.toml")).unwrap(),
        "this is [not toml"
    );
}

#[test]
fn a_server_the_person_is_signed_in_to_is_approved() {
    let env = start();
    let ws = env.dir("ws");
    env.ok(
        &env.dir("home"),
        "alice",
        &["clone", &env.source(REPO), ws.to_str().unwrap()],
    );
    let rig = Rig::new();
    let cfg = rig.base.join("cfg2");
    fs::create_dir_all(&cfg).unwrap();
    fs::write(
        cfg.join("credentials.toml"),
        format!(
            "[servers.\"{}/\"]\nuser = \"alice\"\ntoken = \"t\"\n",
            env.url
        ),
    )
    .unwrap();
    let out = run(&ws, &rig.base.join("home"), &cfg, &["whoami"], &[]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!err.contains("wants to use"), "{err}");
}

fn approvals_of(env: &Env) -> String {
    fs::read_to_string(env.config_dir().join("approvals.toml")).unwrap_or_default()
}

#[test]
fn clone_init_and_config_set_approve_what_they_were_given() {
    let env = start();
    assert!(!approvals_of(&env).contains(&env.url));
    let ws = env.dir("ws");
    env.ok(
        &env.dir("home"),
        "alice",
        &["clone", &env.source(REPO), ws.to_str().unwrap()],
    );
    assert!(approvals_of(&env).contains(&env.url), "clone");

    let env = start();
    let w = env.dir("w");
    env.ok(
        &w,
        "alice",
        &["--repo", "alice/fresh", "init", "--create-on-server"],
    );
    assert!(approvals_of(&env).contains(&env.url), "init");

    let env = start();
    let w = env.dir("w");
    env.ok(&w, "alice", &["init"]);
    env.ok(
        &w,
        "alice",
        &["config", "set", "server", "http://other.example:81"],
    );
    env.ok(
        &w,
        "alice",
        &["config", "set", "editor", "my-editor --wait"],
    );
    let approved = approvals_of(&env);
    assert!(approved.contains("http://other.example:81"), "{approved}");
    assert!(approved.contains("my-editor --wait"), "{approved}");
}

#[test]
fn login_and_migrate_approve_the_server_they_were_given() {
    let env = start();
    env.seed("alice", "Source/a.cpp", "one", None);
    let ws = env.dir("ws");
    env.ok(
        &env.dir("home"),
        "alice",
        &[
            "clone",
            "--no-local-store",
            &env.source(REPO),
            ws.to_str().unwrap(),
        ],
    );
    let rig = Rig::new();
    let cfg = rig.base.join("cfg2");
    let home = rig.base.join("home");
    let typed = ["--server", env.url.as_str()];
    let mut args = typed.to_vec();
    args.push("migrate");
    ok(&run(&ws, &home, &cfg, &args, &[]));
    let approved = fs::read_to_string(cfg.join("approvals.toml")).unwrap();
    assert!(approved.contains(&env.url), "migrate: {approved}");
}

#[test]
fn convert_to_a_pyn_server_approves_the_server() {
    let env = start();
    let rig = Rig::new();
    let git = init_git(&rig, "g");
    fs::write(git.join("a.txt"), "one\n").unwrap();
    let cfg = rig.base.join("cfg2");
    let home = rig.base.join("home");
    let at = |args: &[&str]| {
        run(
            &git,
            &home,
            &cfg,
            args,
            &[("PYN_SERVER", &env.url), ("PYN_REPO", "alice/converted")],
        )
    };
    ok(&at(&["add", "a.txt"]));
    ok(&at(&["commit", "-m", "one"]));
    ok(&at(&[
        "convert",
        "--home",
        "pyn",
        "--yes",
        "--default-branch",
        "main",
    ]));
    let approved = fs::read_to_string(cfg.join("approvals.toml")).unwrap();
    assert!(approved.contains(&env.url), "convert: {approved}");
}

#[test]
fn two_commands_approving_at_once_keep_both() {
    let rig = Rig::new();
    let mut children = Vec::new();
    for i in 0..8 {
        let ws = rig.base.join(format!("w{i}"));
        ok(&rig.pyn(&rig.base, &["init", &format!("w{i}")]));
        children.push((ws, i));
    }
    let spawned: Vec<_> = children
        .iter()
        .map(|(ws, i)| {
            Command::new(env!("CARGO_BIN_EXE_pyn"))
                .args(["config", "set", "editor", &format!("editor-{i}")])
                .current_dir(ws)
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("HOME", rig.base.join("home"))
                .env("PYN_CONFIG_DIR", rig.cfg())
                .stdin(std::process::Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    for mut child in spawned {
        assert!(child.wait().unwrap().success());
    }
    let approved = rig.approvals();
    for i in 0..8 {
        assert!(approved.contains(&format!("editor-{i}")), "{approved}");
    }
    let mode = fs::metadata(rig.cfg().join("approvals.toml"))
        .unwrap()
        .permissions();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
        0o600
    );
}
