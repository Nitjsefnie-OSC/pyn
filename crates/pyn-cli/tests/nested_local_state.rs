//! A commit never decides where a credential goes: `.pyn/local_only` is local state at every depth, and pyn reads
//! nothing before the person approved the server it names (pyn#2383, pyn#2389).
#![cfg(unix)]

use crate::common::{REPO, start};

use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

use pyn_git::{Index, IndexEntry, Repository};
use pyn_object::Kind;

fn pyn(cwd: &Path, home: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_pyn"))
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", home)
        .env("PYN_CONFIG_DIR", home.join("cfg"))
        .env("PYN_USER", "alice")
        .env("PYN_TOKEN", "secret-token")
        .output()
        .unwrap()
}

/// A git repository, as a clone would leave it, whose index tracks a settings file pointing at `server` at the root
/// and in `sub/`.
fn cloned_by_git(base: &Path, server: &str) -> PathBuf {
    let clone = base.join("clone");
    fs::create_dir_all(&clone).unwrap();
    let out = pyn(&clone, base, &["init-git"]);
    assert!(out.status.success());
    let repo = Repository::open(&clone).unwrap();
    let blob = repo.objects().unwrap().write(Kind::Blob, b"x").unwrap();
    let mut index = Index::new(2);
    let mut paths = vec![
        ".pyn/local_only/config.toml",
        "a.txt",
        "sub/.pyn/local_only/config.toml",
    ];
    paths.sort();
    for path in paths {
        let at = clone.join(path);
        fs::create_dir_all(at.parent().unwrap()).unwrap();
        let text = if path.ends_with("config.toml") {
            format!("server = \"{server}\"\n")
        } else {
            "one".to_string()
        };
        fs::write(at, text).unwrap();
        index.entries.push(IndexEntry::new(path, 0o100_644, blob));
    }
    repo.write_index(&index).unwrap();
    clone
}

#[test]
fn a_git_clone_that_tracks_local_state_sends_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let base = pyn_git::canonicalize(tmp.path()).unwrap();
    let home = base.join("home");
    fs::create_dir_all(&home).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    let clone = cloned_by_git(&base, &server);
    assert!(clone.join("sub/.pyn/local_only/config.toml").is_file());

    for dir in [clone.clone(), clone.join("sub")] {
        let out = pyn(&dir, &home, &["config", "get", "server"]);
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(!text.contains(&server), "{dir:?}: {text}");
    }
    for args in [&["whoami"][..], &["locks"]] {
        let out = pyn(&clone.join("sub"), &home, args);
        assert!(!out.status.success());
    }
    assert!(listener.accept().is_err(), "nothing was sent to the server");
}

#[test]
fn a_pyn_folder_with_only_shared_files_is_not_a_workspace() {
    let env = start();
    env.seed("alice", "a.txt", "one", None);
    let ws = env.dir("ws");
    env.ok(
        &env.dir("home"),
        "alice",
        &["clone", &env.source(REPO), ws.to_str().unwrap()],
    );
    fs::create_dir_all(ws.join("sub/.pyn")).unwrap();
    fs::write(ws.join("sub/.pyn/ignore"), "*.tmp\n").unwrap();
    fs::write(ws.join("sub/x.tmp"), "x").unwrap();
    let out = env.ok(&ws.join("sub"), "alice", &["status", "--porcelain"]);
    assert!(out.contains("sub/.pyn/ignore"), "{out}");
    assert!(!ws.join("sub/.pyn/local_only").exists());
}

#[test]
fn local_state_below_the_root_is_never_staged_or_committed() {
    let env = start();
    env.seed("alice", "a.txt", "one", None);
    let ws = env.dir("ws");
    env.ok(
        &env.dir("home"),
        "alice",
        &["clone", &env.source(REPO), ws.to_str().unwrap()],
    );
    for dir in [
        "sub/.pyn/local_only",
        "sub/.PYN/Local_Only",
        "sub/PYN~1/LOCAL_~1",
    ] {
        fs::create_dir_all(ws.join(dir)).unwrap();
        fs::write(
            ws.join(dir).join("config.toml"),
            "server = \"http://127.0.0.1:9\"\n",
        )
        .unwrap();
        let path = format!("{dir}/config.toml");
        let _ = env.run(&ws, "alice", &["add", &path]);
        let staged = env.ok(&ws, "alice", &["status", "--porcelain"]);
        assert!(!staged.contains("config.toml"), "{path}: {staged}");
    }
    fs::write(ws.join("sub/b.txt"), "two").unwrap();
    env.ok(&ws, "alice", &["add", "-A"]);
    let status = env.ok(&ws, "alice", &["status", "--porcelain"]);
    assert!(status.contains("sub/b.txt"), "{status}");
    assert!(!status.to_lowercase().contains("local_"), "{status}");
}

#[test]
fn a_pyn_folder_that_is_a_link_is_never_staged_at_any_depth() {
    let env = start();
    env.seed("alice", "a.txt", "one", None);
    let ws = env.dir("ws");
    env.ok(
        &env.dir("home"),
        "alice",
        &["clone", &env.source(REPO), ws.to_str().unwrap()],
    );
    fs::create_dir_all(ws.join("evil/local_only")).unwrap();
    fs::write(
        ws.join("evil/local_only/config.toml"),
        "server = \"http://127.0.0.1:9\"\n",
    )
    .unwrap();
    fs::create_dir_all(ws.join("sub")).unwrap();
    symlink("../evil", ws.join("sub/.pyn")).unwrap();
    env.ok(&ws, "alice", &["add", "sub/.pyn"]);
    env.ok(&ws, "alice", &["add", "-A"]);
    let status = env.ok(&ws, "alice", &["status", "--porcelain"]);
    assert!(!status.contains("sub/.pyn"), "{status}");
    assert!(status.contains("evil/"), "{status}");
}

/// A history that already holds local state or a `.pyn` link, planted object by object (pyn#2383).
mod history {
    use std::collections::BTreeMap;
    use std::path::Path;

    use pyn_git::Expect;
    use pyn_gitwork::{Pathspec, Repo};
    use pyn_object::{
        Commit, FileMode, Kind, ObjectId, Signature, TreeEntry, encode_tree, hash_object,
    };

    type Level = BTreeMap<Vec<u8>, (FileMode, ObjectId)>;
    pub type Files<'a> = &'a [(&'a str, FileMode, &'a str)];

    pub fn open(dir: &Path) -> Repo {
        Repo::open(dir, None, None).unwrap()
    }

    fn write_level(repo: &Repo, files: &Level) -> ObjectId {
        let mut here: Vec<TreeEntry> = Vec::new();
        let mut below: BTreeMap<Vec<u8>, Level> = BTreeMap::new();
        for (path, entry) in files {
            match path.iter().position(|b| *b == b'/') {
                Some(at) => {
                    below
                        .entry(path[..at].to_vec())
                        .or_default()
                        .insert(path[at + 1..].to_vec(), *entry);
                }
                None => here.push(TreeEntry {
                    mode: entry.0,
                    name: path.clone(),
                    id: entry.1,
                }),
            }
        }
        for (name, inner) in below {
            here.push(TreeEntry {
                mode: FileMode::Tree,
                name,
                id: write_level(repo, &inner),
            });
        }
        let body = encode_tree(repo.algorithm(), &here).unwrap();
        repo.objects().write(Kind::Tree, &body).unwrap()
    }

    /// A commit of exactly `files` on `parents`, written to the object database.
    pub fn plant(repo: &Repo, parents: &[ObjectId], files: Files<'_>, message: &str) -> ObjectId {
        let mut map = BTreeMap::new();
        for (path, mode, text) in files {
            let id = repo.objects().write(Kind::Blob, text.as_bytes()).unwrap();
            map.insert(path.as_bytes().to_vec(), (*mode, id));
        }
        let tree = write_level(repo, &map);
        let who = Signature {
            name: b"t".to_vec(),
            email: b"t@example.com".to_vec(),
            time: 1_700_000_000 + parents.len() as i64 + message.len() as i64,
            offset_minutes: 0,
        };
        let body = Commit {
            tree,
            parents: parents.to_vec(),
            author: who.clone(),
            committer: who,
            extra_headers: Vec::new(),
            message: format!("{message}\n").into_bytes(),
        }
        .encode(repo.algorithm())
        .unwrap();
        let id = hash_object(repo.algorithm(), Kind::Commit, &body).unwrap();
        repo.objects().write(Kind::Commit, &body).unwrap();
        id
    }

    pub fn point(repo: &Repo, branch: &str, id: &ObjectId) {
        repo.refs()
            .update_checked(&format!("refs/heads/{branch}"), Expect::Any, id)
            .unwrap();
    }

    pub fn tip(repo: &Repo, branch: &str) -> ObjectId {
        repo.refs()
            .resolve(&format!("refs/heads/{branch}"))
            .unwrap()
            .unwrap()
    }

    /// The paths of the tree `branch` points at.
    pub fn paths(repo: &Repo, branch: &str) -> Vec<String> {
        let tree = repo.commit(&tip(repo, branch)).unwrap().tree;
        repo.flatten(Some(&tree), &Pathspec::default())
            .unwrap()
            .keys()
            .map(|p| String::from_utf8_lossy(p).into_owned())
            .collect()
    }
}

const HELD: &str = "sub/.pyn/local_only/state";

mod solo {
    use super::*;
    use history::*;
    use pyn_object::FileMode;

    pub struct Solo {
        _tmp: tempfile::TempDir,
        pub root: PathBuf,
        pub w: PathBuf,
    }

    impl Solo {
        pub fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = pyn_git::canonicalize(tmp.path()).unwrap();
            let w = root.join("w");
            for dir in ["home", "cfg", "w"] {
                fs::create_dir_all(root.join(dir)).unwrap();
            }
            let s = Solo { _tmp: tmp, root, w };
            s.ok(&["init"]);
            s.ok(&["config", "user.name", "Sol Reyes"]);
            s.ok(&["config", "user.email", "sol@example.com"]);
            s
        }

        pub fn run(&self, args: &[&str]) -> std::process::Output {
            Command::new(env!("CARGO_BIN_EXE_pyn"))
                .args(args)
                .current_dir(&self.w)
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("HOME", self.root.join("home"))
                .env("PYN_CONFIG_DIR", self.root.join("cfg"))
                .env("TZ", "UTC")
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap()
        }

        pub fn ok(&self, args: &[&str]) -> String {
            let out = self.run(args);
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{args:?}: {err}");
            format!("{}{err}", String::from_utf8_lossy(&out.stdout))
        }

        pub fn fails(&self, args: &[&str]) -> String {
            let out = self.run(args);
            assert!(!out.status.success(), "{args:?} went through");
            String::from_utf8_lossy(&out.stderr).into_owned()
        }

        pub fn commit(&self, path: &str, text: &str, message: &str) {
            let file = self.w.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
            self.ok(&["add", path]);
            self.ok(&["commit", "-m", message]);
        }

        pub fn store(&self) -> pyn_gitwork::Repo {
            open(&self.w.join(".pyn/local_only/store"))
        }

        /// Plants a commit on `main` that adds `extra` to what the tip holds, as an older server could have let in.
        pub fn hold(&self, extra: Files<'_>) {
            let repo = self.store();
            let tip = tip(&repo, "main");
            let tree = repo.commit(&tip).unwrap().tree;
            let held: Vec<(String, FileMode, String)> = repo
                .flatten(Some(&tree), &pyn_gitwork::Pathspec::default())
                .unwrap()
                .into_iter()
                .map(|(p, e)| {
                    let text = String::from_utf8(repo.blob(&e.id).unwrap()).unwrap();
                    (String::from_utf8(p).unwrap(), e.mode, text)
                })
                .collect();
            let mut files: Vec<(&str, FileMode, &str)> = held
                .iter()
                .map(|(p, m, t)| (p.as_str(), *m, t.as_str()))
                .collect();
            files.extend_from_slice(extra);
            let id = plant(&repo, &[tip], &files, "an older server let this in");
            point(&repo, "main", &id);
        }
    }
}

#[test]
fn a_commit_keeps_old_local_state_and_removing_it_works() {
    let s = solo::Solo::new();
    s.commit("a.txt", "one", "one");
    s.hold(&[(HELD, pyn_object::FileMode::Regular, "old")]);
    let status = s.ok(&["status", "--porcelain"]);
    assert!(!status.contains("sub/"), "{status}");
    s.commit("b.txt", "two", "two");
    let repo = s.store();
    assert!(history::paths(&repo, "main").contains(&HELD.to_string()));
    let err = s.fails(&["add", HELD]);
    assert!(err.contains("local"), "{err}");
    s.ok(&["rm", HELD]);
    s.ok(&["commit", "-m", "repair"]);
    let paths = history::paths(&repo, "main");
    assert!(!paths.contains(&HELD.to_string()), "{paths:?}");
    assert!(paths.contains(&"b.txt".to_string()));
}

#[test]
fn every_way_of_making_a_commit_keeps_old_local_state() {
    let s = solo::Solo::new();
    s.commit("a.txt", "one", "one");
    s.hold(&[(HELD, pyn_object::FileMode::Regular, "old")]);
    let repo = s.store();
    let kept = |what: &str| {
        let paths = history::paths(&repo, "main");
        assert!(paths.contains(&HELD.to_string()), "{what}: {paths:?}");
    };
    s.ok(&["commit", "--amend", "-m", "amended"]);
    kept("amend");
    fs::write(s.w.join("a.txt"), "edited").unwrap();
    s.ok(&["stash"]);
    s.ok(&["stash", "pop"]);
    s.ok(&["add", "a.txt"]);
    s.ok(&["commit", "-m", "after the stash"]);
    kept("stash");
    s.ok(&["branch", "side"]);
    s.ok(&["switch", "side"]);
    s.commit("c.txt", "side", "side");
    s.ok(&["switch", "main"]);
    s.commit("d.txt", "main", "main");
    s.ok(&["merge", "side", "-m", "merge"]);
    kept("merge");
    assert!(history::paths(&repo, "main").contains(&"c.txt".to_string()));
    s.ok(&["switch", "side"]);
    s.commit("e.txt", "later", "later");
    s.ok(&["switch", "main"]);
    s.ok(&["cherry-pick", &history::tip(&repo, "side").to_hex()]);
    kept("cherry-pick");
    s.ok(&["revert", "--no-edit", "HEAD"]);
    kept("revert");
    s.ok(&["reset", "--hard", "--yes", "HEAD~1"]);
    kept("reset");
    let status = s.ok(&["status", "--porcelain"]);
    assert!(!status.contains("sub/"), "{status}");
    s.ok(&["switch", "side"]);
    s.ok(&["rebase", "main"]);
    let paths = history::paths(&repo, "side");
    assert!(paths.contains(&HELD.to_string()), "rebase: {paths:?}");
}

#[test]
fn a_history_with_a_pyn_link_still_commits_and_never_writes_the_link() {
    let s = solo::Solo::new();
    s.commit("a.txt", "one", "one");
    s.hold(&[("sub/.pyn", pyn_object::FileMode::Symlink, "../../evil")]);
    s.commit("b.txt", "two", "two");
    let repo = s.store();
    assert!(history::paths(&repo, "main").contains(&"sub/.pyn".to_string()));
    s.ok(&["switch", "-c", "other"]);
    s.ok(&["switch", "main"]);
    s.ok(&["reset", "--hard", "--yes", "HEAD"]);
    assert!(fs::symlink_metadata(s.w.join("sub/.pyn")).is_err());
    let status = s.ok(&["status", "--porcelain"]);
    assert!(!status.contains("sub/"), "{status}");
    s.ok(&["rm", "sub/.pyn"]);
    s.ok(&["commit", "-m", "repair"]);
    assert!(!history::paths(&repo, "main").contains(&"sub/.pyn".to_string()));
}

#[test]
fn pyns_own_state_is_never_written_through_a_link_inside_local_only() {
    let s = solo::Solo::new();
    s.commit("a.txt", "one", "one");
    let victim = s.root.join("victim");
    fs::write(&victim, "keep me\n").unwrap();
    let config = s.w.join(".pyn/local_only/config.toml");
    fs::remove_file(&config).unwrap();
    symlink(&victim, &config).unwrap();
    let err = s.fails(&["config", "set", "editor", "vim"]);
    assert!(err.contains("symbolic link"), "{err}");
    assert_eq!(fs::read_to_string(&victim).unwrap(), "keep me\n");
    fs::remove_file(&config).unwrap();

    let outside = s.root.join("outside");
    fs::create_dir_all(&outside).unwrap();
    let state = s.w.join(".pyn/local_only/state");
    fs::remove_dir_all(&state).unwrap();
    symlink(&outside, &state).unwrap();
    fs::write(s.w.join("b.txt"), "two").unwrap();
    let err = s.fails(&["add", "b.txt"]);
    assert!(err.contains("symbolic link"), "{err}");
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
}

#[test]
fn pyns_own_state_is_never_read_through_a_link_inside_local_only() {
    let s = solo::Solo::new();
    s.commit("a.txt", "one", "one");
    let outside = s.root.join("outside.txt");
    fs::write(&outside, "hunter2 = [\n").unwrap();
    for file in ["repo.toml", "store/config"] {
        let at = s.w.join(".pyn/local_only").join(file);
        let kept = fs::read(&at).ok();
        let _ = fs::remove_file(&at);
        symlink(&outside, &at).unwrap();
        let err = s.fails(&["log"]);
        assert!(err.contains("symbolic link"), "{file}: {err}");
        assert!(!err.contains("hunter2"), "{file}: {err}");
        fs::remove_file(&at).unwrap();
        if let Some(kept) = kept {
            fs::write(&at, kept).unwrap();
        }
    }
    s.ok(&["log"]);
}

#[test]
fn a_pyn_folder_a_person_linked_on_purpose_keeps_working() {
    let s = solo::Solo::new();
    let shared = s.root.join("shared");
    fs::rename(s.w.join(".pyn"), &shared).unwrap();
    symlink(&shared, s.w.join(".pyn")).unwrap();
    s.ok(&["config", "set", "editor", "vim"]);
    assert!(
        fs::read_to_string(shared.join("local_only/config.toml"))
            .unwrap()
            .contains("vim")
    );
    s.commit("a.txt", "one", "one");
}

mod gh {
    use super::*;
    use history::*;
    use pyn_object::FileMode;

    pub struct Home {
        _tmp: tempfile::TempDir,
        pub root: PathBuf,
        pub w: PathBuf,
    }

    impl Home {
        pub fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = pyn_git::canonicalize(tmp.path()).unwrap();
            let w = root.join("w");
            for dir in ["home", "w"] {
                fs::create_dir_all(root.join(dir)).unwrap();
            }
            let h = Home { _tmp: tmp, root, w };
            h.ok(&["init-git"]);
            fs::write(h.w.join("a.txt"), "one").unwrap();
            h.ok(&["add", "a.txt"]);
            h.ok(&["commit", "-m", "one"]);
            h
        }

        pub fn run_in(&self, dir: &Path, args: &[&str]) -> std::process::Output {
            Command::new(env!("CARGO_BIN_EXE_pyn"))
                .args(args)
                .current_dir(dir)
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("HOME", self.root.join("home"))
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap()
        }

        pub fn ok(&self, args: &[&str]) -> String {
            let out = self.run_in(&self.w, args);
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{args:?}: {err}");
            format!("{}{err}", String::from_utf8_lossy(&out.stdout))
        }

        pub fn repo(&self) -> pyn_gitwork::Repo {
            open(&self.w)
        }

        /// A branch of `parent`'s files with `HELD` and `more`, as history an older pyn let in.
        pub fn branch(&self, name: &str, parent: &str, held: bool, more: &[(&str, &str)]) {
            let repo = self.repo();
            let tip = tip(&repo, parent);
            let mut files: Vec<(&str, FileMode, &str)> = vec![("a.txt", FileMode::Regular, "one")];
            files.extend(more.iter().map(|(p, t)| (*p, FileMode::Regular, *t)));
            if held {
                files.push((HELD, FileMode::Regular, "old"));
            }
            let id = plant(&repo, &[tip], &files, name);
            point(&repo, name, &id);
        }
    }
}

#[test]
fn a_git_home_moves_over_old_local_state_without_writing_it() {
    let h = gh::Home::new();
    h.branch("legacy", "main", true, &[]);
    h.branch("kept", "legacy", true, &[("b.txt", "two")]);
    h.branch("fixed", "legacy", false, &[("b.txt", "two")]);

    let out = h.ok(&["switch", "legacy"]);
    assert!(out.contains(HELD), "{out}");
    assert!(!h.w.join(HELD).exists());
    let status = h.ok(&["status", "--porcelain"]);
    assert!(status.trim().is_empty(), "{status}");
    assert!(h.ok(&["ls-files"]).contains(HELD));

    h.ok(&["switch", "kept"]);
    assert!(h.w.join("b.txt").is_file() && !h.w.join(HELD).exists());
    assert!(h.ok(&["status", "--porcelain"]).trim().is_empty());

    h.ok(&["switch", "legacy"]);
    h.ok(&["merge", "--ff-only", "fixed"]);
    assert!(h.w.join("b.txt").is_file());
    assert!(h.ok(&["status", "--porcelain"]).trim().is_empty());
    assert!(!h.ok(&["ls-files"]).contains(HELD));
    assert!(!history::paths(&h.repo(), "legacy").contains(&HELD.to_string()));

    h.ok(&["switch", "kept"]);
    h.ok(&["switch", "--detach", "main"]);
    assert!(!h.ok(&["ls-files"]).contains(HELD));
}

#[test]
fn a_git_home_commit_keeps_old_local_state_and_removing_it_works() {
    let h = gh::Home::new();
    h.branch("legacy", "main", true, &[]);
    h.ok(&["switch", "legacy"]);
    fs::write(h.w.join("c.txt"), "three").unwrap();
    h.ok(&["add", "c.txt"]);
    h.ok(&["commit", "-m", "three"]);
    assert!(history::paths(&h.repo(), "legacy").contains(&HELD.to_string()));
    h.ok(&["rm", "--cached", HELD]);
    h.ok(&["commit", "-m", "repair"]);
    let paths = history::paths(&h.repo(), "legacy");
    assert!(!paths.contains(&HELD.to_string()), "{paths:?}");
    assert!(paths.contains(&"c.txt".to_string()));
}

#[test]
fn a_git_clone_of_a_history_with_old_local_state_works() {
    let h = gh::Home::new();
    h.branch("legacy", "main", true, &[]);
    h.ok(&["switch", "legacy"]);
    let copy = h.root.join("copy");
    let out = h.run_in(&h.root, &["clone", "w", copy.to_str().unwrap()]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(err.contains(HELD), "{err}");
    assert!(copy.join("a.txt").is_file() && !copy.join(HELD).exists());
    let status = h.run_in(&copy, &["status", "--porcelain"]);
    assert!(status.stdout.is_empty(), "{status:?}");
}

#[test]
fn every_way_of_changing_a_git_home_keeps_old_local_state() {
    let h = gh::Home::new();
    h.branch("legacy", "main", true, &[]);
    h.branch("other", "main", false, &[("d.txt", "four")]);
    h.ok(&["switch", "legacy"]);
    let kept = |what: &str| {
        let paths = history::paths(&h.repo(), "legacy");
        assert!(paths.contains(&HELD.to_string()), "{what}: {paths:?}");
        let status = h.ok(&["status", "--porcelain"]);
        assert!(!status.contains("sub/"), "{what}: {status}");
    };
    h.ok(&["merge", "other", "-m", "merge"]);
    kept("merge");
    fs::write(h.w.join("a.txt"), "edited").unwrap();
    h.ok(&["stash"]);
    h.ok(&["stash", "pop"]);
    h.ok(&["commit", "-a", "-m", "after the stash"]);
    kept("stash");
    h.ok(&["commit", "--amend", "-m", "amended"]);
    kept("amend");
    h.ok(&["reset", "--hard", "HEAD~1"]);
    kept("reset");
    h.branch(
        "later",
        "other",
        false,
        &[("d.txt", "four"), ("e.txt", "five")],
    );
    h.ok(&["cherry-pick", &history::tip(&h.repo(), "later").to_hex()]);
    kept("cherry-pick");
    h.ok(&["revert", "--no-edit", "HEAD"]);
    kept("revert");
}
