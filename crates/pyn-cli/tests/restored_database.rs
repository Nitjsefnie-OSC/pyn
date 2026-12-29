//! A real server over a database restored under it with `pg_dump` and `pg_restore` (pyn#2846): no exclusive revision
//! number is given out again. Needs `PYN_DATABASE_URL` and the PostgreSQL client tools.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::common;

use common::real::Server;
use pyn_postgres::PgMetadataStore;

const MAP: &str = "Content/m.umap";
/// Any number from before this is one the line counted up to; after a restore they start at the current time.
const COUNTED: u64 = 1_000_000_000;

struct Restored {
    server: Server,
    // Drops the schema with the test.
    _store: PgMetadataStore,
    url: String,
    schema: String,
    dump: PathBuf,
    /// Bob changes a shared file beside each version he publishes.
    with_shared: bool,
}

fn tool(name: &str, args: &[&str]) {
    let out = Command::new(name)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("{name}: {e}; install the PostgreSQL client tools"));
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{name} {args:?} failed: {text}");
}

impl Restored {
    /// A server with `alice/game` holding the map's first version.
    async fn start() -> Self {
        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let store = PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap();
        let schema = store.scratch_schema().unwrap().to_string();
        let joiner = if url.contains('?') { '&' } else { '?' };
        let scoped = format!("{url}{joiner}options=-csearch_path%3D{schema}");
        let server = Server::start_with_env(&[("PYN_DATABASE_URL", &scoped)]);
        server.provision();
        server.seed(MAP, "first");
        let dump = server.dir("dump").join("db.dump");
        Self {
            server,
            _store: store,
            url,
            schema,
            dump,
            with_shared: false,
        }
    }

    fn back_up(&self) {
        let file = self.dump.to_str().unwrap();
        let schema = format!("--schema={}", self.schema);
        tool(
            "pg_dump",
            &["--format=custom", &schema, "--file", file, &self.url],
        );
    }

    /// Replaces the schema with the dump while the server runs.
    fn restore(&self) {
        let drop = format!("DROP SCHEMA \"{}\" CASCADE", self.schema);
        tool(
            "psql",
            &[
                "--no-psqlrc",
                "-v",
                "ON_ERROR_STOP=1",
                "-c",
                &drop,
                &self.url,
            ],
        );
        let file = self.dump.to_str().unwrap();
        tool(
            "pg_restore",
            &["--exit-on-error", "--dbname", &self.url, file],
        );
    }

    fn clone(&self, user: &str, name: &str) -> PathBuf {
        let dir = self.server.dir(name);
        let source = self.server.source();
        self.server
            .ok(&dir, user, &["clone", &source, dir.to_str().unwrap()]);
        dir
    }

    /// Bob publishes `text` as `path` from a clone of his own.
    fn publish(&self, path: &str, text: &str) {
        let ws = self.clone("bob", &self.fresh("publish"));
        if ws.join(path).exists() {
            self.server.ok(&ws, "bob", &["lock", path]);
            write(&ws, path, text);
        } else {
            std::fs::write(ws.join(path), text).unwrap();
            self.server.ok(&ws, "bob", &["lock", path]);
        }
        if self.with_shared {
            std::fs::create_dir_all(ws.join("Source")).unwrap();
            std::fs::write(ws.join("Source/a.cpp"), format!("from bob {text}\n")).unwrap();
            self.server.ok(&ws, "bob", &["add", "Source/a.cpp"]);
        }
        self.server.ok(&ws, "bob", &["add", path]);
        self.server.ok(&ws, "bob", &["commit", "-m", text]);
        self.server.ok(&ws, "bob", &["push"]);
    }

    fn fresh(&self, name: &str) -> String {
        static USED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = USED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        format!("{name}{n}")
    }

    fn ok(&self, ws: &Path, args: &[&str]) -> String {
        self.server.ok(ws, "alice", args)
    }

    fn map_on(&self, branch: &str) -> String {
        let check = self.clone("alice", &self.fresh("check"));
        if branch != "main" {
            self.ok(&check, &["switch", branch]);
        }
        std::fs::read_to_string(check.join(MAP)).unwrap()
    }

    /// The number of the map's newest version.
    fn newest(&self) -> u64 {
        let cwd = self.server.dir("outside");
        let out = self.ok(&cwd, &["history", MAP, "--repo", "alice/game", "--json"]);
        let doc: serde_json::Value = serde_json::from_str(&out).unwrap();
        numbers(&doc).into_iter().max().unwrap()
    }

    /// The server's own check and the CLI's find no break.
    fn verifies(&self) {
        let cwd = self.server.dir("verify");
        let out = self.ok(&cwd, &["verify", "-v", "--repo", "alice/game"]);
        assert!(!out.contains("broken_link"), "{out}");
    }
}

fn numbers(doc: &serde_json::Value) -> Vec<u64> {
    match doc {
        serde_json::Value::Array(all) => all.iter().flat_map(numbers).collect(),
        serde_json::Value::Object(fields) => fields
            .iter()
            .flat_map(|(k, v)| match (k.as_str(), v.as_u64()) {
                ("id" | "revision", Some(n)) => vec![n],
                _ => numbers(v),
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn write(ws: &Path, path: &str, text: &str) {
    let file = ws.join(path);
    let mut perms = std::fs::metadata(&file).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    std::fs::set_permissions(&file, perms).unwrap();
    std::fs::write(file, text).unwrap();
}

/// The setup of pyn#2775: `lock` brings the lost version in over a `main` that stays at the first one, `backup` starts
/// there with a commit of "mine", and after the restore the server gets "bob".
async fn lost_under_a_commit() -> (Restored, PathBuf) {
    let mut at = Restored::start().await;
    at.server.seed("Source/a.cpp", "one");
    at.with_shared = true;
    at.back_up();
    let ws = at.clone("alice", "ws");
    at.publish(MAP, "lost");
    at.ok(&ws, &["lock", MAP]);
    assert_eq!(std::fs::read_to_string(ws.join(MAP)).unwrap(), "lost");
    at.ok(&ws, &["switch", "-c", "backup"]);
    write(&ws, MAP, "mine");
    at.ok(&ws, &["commit", "-am", "mine"]);
    at.restore();
    at.publish(MAP, "bob");
    (at, ws)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL and pg_dump"]
async fn a_work_tree_without_the_record_of_a_lost_version_does_not_replace_the_newer_one() {
    for linked in [false, true] {
        let (at, ws) = lost_under_a_commit().await;
        let tree = if linked {
            let tree = at.server.dir("tree");
            at.ok(&ws, &["worktree", "add", tree.to_str().unwrap(), "main"]);
            at.ok(&ws, &["switch", "--detach"]);
            tree
        } else {
            at.ok(&ws, &["switch", "main"]);
            std::fs::remove_file(ws.join(".pyn/local_only/state/lines.json")).unwrap();
            ws.clone()
        };
        let run = |args: &[&str]| at.server.run_with(&tree, "alice", args, None);
        at.ok(&tree, &["pull", "--no-rebase"]);
        // The lock is retaken, for the newer version.
        at.ok(&tree, &["lock", MAP]);
        at.ok(&tree, &["switch", "backup"]);
        at.ok(
            &tree,
            &["branch", "--set-upstream-to=origin/main", "backup"],
        );
        run(&["pull", "--no-rebase"]);
        at.server.fails(&tree, "alice", &["push"]);
        assert_eq!(at.map_on("main"), "bob", "linked {linked}");
        at.verifies();
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL and pg_dump"]
async fn a_lost_commit_picked_onto_the_newer_version_and_resolved_stays_pushable() {
    let (at, ws) = lost_under_a_commit().await;
    at.ok(&ws, &["switch", "main"]);
    at.ok(&ws, &["fetch"]);
    at.ok(&ws, &["switch", "-c", "newer", "origin/main"]);
    at.server.fails(&ws, "alice", &["cherry-pick", "backup"]);
    at.ok(&ws, &["lock", MAP]);
    at.ok(&ws, &["checkout", "--theirs", "--", MAP]);
    at.ok(&ws, &["add", MAP]);
    at.ok(&ws, &["cherry-pick", "--continue"]);
    at.ok(&ws, &["switch", "main"]);
    at.ok(&ws, &["pull", "--no-rebase"]);
    at.ok(&ws, &["switch", "newer"]);
    at.ok(&ws, &["branch", "--set-upstream-to=origin/main", "newer"]);
    at.ok(&ws, &["push"]);
    assert_eq!(at.map_on("main"), "mine");
    at.verifies();
}

/// A workspace of no server, with the policy that makes `Content/` exclusive.
fn solo(at: &Restored, name: &str) -> PathBuf {
    let ws = at.server.dir(name);
    at.ok(&ws, &["init"]);
    std::fs::create_dir_all(ws.join("Content")).unwrap();
    std::fs::create_dir_all(ws.join(".pyn")).unwrap();
    std::fs::write(ws.join(".pyn/pyn.toml"), common::real::POLICY).unwrap();
    ws
}

/// An empty repository `alice/<name>`, and its address.
fn empty_repo(at: &Restored, name: &str) -> String {
    let cwd = at.server.dir("admin");
    at.ok(&cwd, &["repo", "create", name, "--no-policy"]);
    format!("{}/alice/{name}", at.server.url)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL and pg_dump"]
async fn a_first_push_to_a_restored_server_goes_on_as_any_other() {
    let at = Restored::start().await;
    at.back_up();
    at.restore();
    let ws = solo(&at, "solo");
    for text in ["one", "two"] {
        std::fs::write(ws.join(MAP), text).unwrap();
        at.ok(&ws, &["add", "-A"]);
        at.ok(&ws, &["commit", "-m", text]);
    }
    let url = empty_repo(&at, "solo");
    at.ok(&ws, &["remote", "add", "origin", &url]);
    at.ok(&ws, &["push", "-u", "origin", "main"]);

    at.ok(&ws, &["edit", MAP]);
    write(&ws, MAP, "three");
    at.ok(&ws, &["commit", "-am", "three"]);
    at.ok(&ws, &["lock", MAP]);
    at.ok(&ws, &["push"]);
    at.ok(&ws, &["verify"]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL and pg_dump"]
async fn every_way_of_numbering_stays_above_a_dump_restored_twice() {
    let at = Restored::start().await;
    at.back_up();
    assert_eq!(at.newest(), 1);

    at.restore();
    // A commit through the API, on the path's existing line and on a new one.
    at.publish(MAP, "second");
    at.publish("Content/new.umap", "new");
    let first = at.newest();
    assert!(first > COUNTED, "{first}");
    at.verifies();

    std::thread::sleep(std::time::Duration::from_millis(1100));
    at.restore();
    // A push, then a merge on the server.
    let ws = at.clone("alice", "ws");
    at.ok(&ws, &["lock", MAP]);
    write(&ws, MAP, "pushed");
    at.ok(&ws, &["commit", "-am", "pushed"]);
    at.ok(&ws, &["push"]);
    let pushed = at.newest();
    assert!(pushed > first, "{pushed} after {first}");
    at.ok(&ws, &["switch", "-c", "feature"]);
    at.ok(&ws, &["lock", MAP]);
    write(&ws, MAP, "merged");
    at.ok(&ws, &["commit", "-am", "merged"]);
    at.ok(&ws, &["push", "-u", "origin", "feature"]);
    at.ok(&ws, &["pr", "create", "--title", "t", "--base", "main"]);
    at.ok(&ws, &["pr", "merge", "1"]);
    assert_eq!(at.map_on("main"), "merged");
    assert!(at.newest() > pushed);
    at.verifies();

    // The first push to an empty repository is written apart.
    let cwd = at.server.dir("admin");
    at.ok(&cwd, &["repo", "create", "other", "--no-policy"]);
    let source = format!("{}/alice/other", at.server.url);
    let other = at.server.dir("other");
    at.ok(&other, &["init"]);
    std::fs::create_dir_all(other.join("Content")).unwrap();
    std::fs::create_dir_all(other.join(".pyn")).unwrap();
    std::fs::write(other.join(".pyn/pyn.toml"), common::real::POLICY).unwrap();
    std::fs::write(other.join("Content/i.umap"), "imported").unwrap();
    at.ok(&other, &["add", "-A"]);
    at.ok(&other, &["commit", "-m", "import"]);
    at.ok(&other, &["remote", "add", "origin", &source]);
    at.ok(&other, &["push", "-u", "origin", "main"]);
    let out = at.ok(
        &cwd,
        &[
            "history",
            "Content/i.umap",
            "--repo",
            "alice/other",
            "--json",
        ],
    );
    let doc: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert!(numbers(&doc).iter().all(|n| *n > COUNTED), "{out}");
    at.ok(&cwd, &["verify", "--repo", "alice/other"]);
}
