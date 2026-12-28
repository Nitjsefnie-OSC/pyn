//! Common reads and small pushes cost about the same on 1,000 and 100,000 commits of the same files, on PostgreSQL
//! (#2555). Seeding takes minutes, so it runs only with `PYN_MEASURE=1` (docs/ci.md).

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use pyn_core::commit_record::{TreeChange, tree_of};
use pyn_core::memory::MemoryObjectStore;
use pyn_core::{
    AccessConfig, AccessService, FileMode, HistoryCursor, ObjectId, RegistrationMode, RepoPath,
    Repositories, Rules, SystemClock,
};
use pyn_object::{Algorithm, Kind, Signature, hash_object};
use pyn_pack::{FrameKind, PackWriter};
use pyn_postgres::PgMetadataStore;
use pyn_server::auth::BearerAuth;
use pyn_server::request_limits::RequestLimits;
use pyn_server::{AppState, router_with};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::cred::{Cred, WithCred};

const SMALL: usize = 1_000;
const LARGE: usize = 100_000;
/// The allowed difference: the large history may take this many times as long, plus the slack for noise.
const RATIO: u32 = 2;
const SLACK: Duration = Duration::from_millis(20);
const SAMPLES: usize = 9;

/// Commits in one seeding push.
const BATCH: usize = 5_000;
const SHARED: usize = 200;
const EXCLUSIVE: usize = 20;
const ARCHIVED: usize = 10;
/// The commit whose pages are read as "far back": as deep in the past in both histories.
const DEEP: usize = 100;
/// Removed by the second commit.
const GONE: &str = "Source/gone.txt";

const RULES: &str = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\"]\n";
/// The first commit's policy, so `WAS` has a number before the second commit makes it shared.
const RULES_FIRST: &str =
    "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\", \"Mixed/\"]\n";
/// Numbered while exclusive, then written once without a number.
const WAS: &str = "Mixed/was.txt";
const PASSWORD: &str = "correct horse battery";
const T0: i64 = 1_790_000_000;
const REPO: &str = "/v1/repos/alice/game";

fn shared_path(i: usize) -> String {
    format!("Source/m{:02}/f{:02}.txt", i / 20, i % 20)
}

struct World {
    app: Router,
    store: Arc<PgMetadataStore>,
    token: String,
    files: BTreeMap<String, ObjectId>,
    head: Option<ObjectId>,
    /// Commits built so far.
    made: usize,
    sent_trees: HashSet<ObjectId>,
    deep: Option<ObjectId>,
}

/// A packed push being built.
struct Batch {
    pack: PackWriter<Vec<u8>>,
}

impl Batch {
    fn new() -> Self {
        Self {
            pack: PackWriter::new(Vec::new()).unwrap(),
        }
    }
}

impl World {
    async fn new(url: &str) -> Self {
        let store = Arc::new(
            PgMetadataStore::connect_in_scratch_schema(url)
                .await
                .unwrap(),
        );
        let clock = Arc::new(SystemClock);
        let objects = Arc::new(pyn_core::ChunkedBackend::new(Arc::new(
            MemoryObjectStore::new(),
        )));
        let access = Arc::new(
            AccessService::new(
                store.clone(),
                clock.clone(),
                Arc::new(pyn_core::MemoryLimitEvents::new()),
            )
            .with_config(AccessConfig {
                registration: RegistrationMode::Open,
                require_email_verification: false,
                ..AccessConfig::default()
            })
            .with_registry(store.clone())
            .with_audit(store.clone()),
        );
        let repos = Arc::new(Repositories::new(
            store.clone(),
            objects.clone(),
            store.clone(),
            access.clone(),
            clock,
            Rules::from_toml(RULES_FIRST).unwrap(),
        ));
        let app = router_with(
            AppState {
                repos,
                objects,
                access: access.clone(),
                auth: Arc::new(BearerAuth { access }),
                dev_auth: None,
                trusted_proxies: Default::default(),
                updates: None,
                storage: Default::default(),
                certificate: Default::default(),
                ready: Default::default(),
            },
            RequestLimits {
                request_timeout: None,
                ..Default::default()
            },
        );
        let mut world = Self {
            app,
            store,
            token: String::new(),
            files: BTreeMap::new(),
            head: None,
            made: 0,
            sent_trees: HashSet::new(),
            deep: None,
        };
        world.sign_up().await;
        world
    }

    async fn sign_up(&mut self) {
        let account = json!({"username": "alice", "password": PASSWORD});
        self.json("POST", "/v1/register", Some(&account)).await;
        let login = self.json("POST", "/v1/login", Some(&account)).await;
        self.token = login["token"].as_str().unwrap().to_string();
        let repo = json!({"name": "game", "starter_policy": false});
        self.json("POST", "/v1/repos", Some(&repo)).await;
        // Both caps are set, so that writes and uploads are checked against them.
        sqlx::query(
            "INSERT INTO owner_limits (owner, max_storage_bytes) SELECT id, 1000000000000 FROM users",
        )
        .execute(self.store.pool())
        .await
        .unwrap();
        let cap = json!({"storage_bytes": 1_000_000_000_000_u64});
        self.json("PUT", &format!("{REPO}/storage-cap"), Some(&cap))
            .await;
    }

    /// The answer's body and the time it took; any failure ends the test.
    async fn call(
        &self,
        method: &str,
        uri: &str,
        kind: &str,
        body: Vec<u8>,
    ) -> (Vec<u8>, Duration) {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", kind)
            .header("content-length", body.len());
        if !self.token.is_empty() {
            request = request.cred(&Cred::bearer(&self.token));
        }
        let request = request.body(Body::from(body)).unwrap();
        let started = Instant::now();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let took = started.elapsed();
        assert!(
            status.is_success(),
            "{method} {uri}: {status} {}",
            String::from_utf8_lossy(&body)
        );
        (body.to_vec(), took)
    }

    async fn json(&self, method: &str, uri: &str, body: Option<&Value>) -> Value {
        let bytes = body.map_or_else(Vec::new, |v| v.to_string().into_bytes());
        let (answer, _) = self.call(method, uri, "application/json", bytes).await;
        serde_json::from_slice(&answer).unwrap_or(Value::Null)
    }

    fn blob(&self, batch: &mut Batch, text: String) -> ObjectId {
        batch.pack.object(FrameKind::Blob, text.as_bytes()).unwrap();
        hash_object(Algorithm::Sha256, Kind::Blob, text.as_bytes()).unwrap()
    }

    /// Adds a commit of the current files to `batch`, on top of the last one.
    fn commit(&mut self, batch: &mut Batch) {
        let tree = tree_of(
            self.files
                .iter()
                .map(|(p, id)| TreeChange {
                    path: RepoPath::from_stored(p.as_str()).unwrap(),
                    mode: FileMode::Regular,
                    id: *id,
                    removed: false,
                })
                .collect(),
        )
        .unwrap();
        let signed = Signature {
            name: b"alice".to_vec(),
            email: b"alice@example.test".to_vec(),
            time: T0 + i64::try_from(self.made).unwrap(),
            offset_minutes: 0,
        };
        let raw = pyn_object::Commit {
            tree: tree.root,
            parents: self.head.into_iter().collect(),
            author: signed.clone(),
            committer: signed,
            extra_headers: vec![],
            message: format!("commit {}\n", self.made).into_bytes(),
        }
        .encode(Algorithm::Sha256)
        .unwrap();
        for (id, body) in tree.trees {
            if self.sent_trees.insert(id) {
                batch.pack.object(FrameKind::Tree, &body).unwrap();
            }
        }
        batch.pack.object(FrameKind::Commit, &raw).unwrap();
        let id = hash_object(Algorithm::Sha256, Kind::Commit, &raw).unwrap();
        if self.made == DEEP {
            self.deep = Some(id);
        }
        self.head = Some(id);
        self.made += 1;
    }

    /// The next commit of the history: the first adds every file, each later one edits one.
    fn step(&mut self, batch: &mut Batch) {
        let n = self.made;
        if n == 0 {
            let shared = (0..SHARED).map(shared_path);
            let exclusive = (0..EXCLUSIVE).map(|i| format!("Content/e{i:02}.umap"));
            let archived = (0..ARCHIVED).map(|i| format!("Archive/old{i:02}.txt"));
            for path in shared.chain(exclusive).chain(archived).collect::<Vec<_>>() {
                let id = self.blob(batch, format!("first {path}"));
                self.files.insert(path, id);
            }
            let id = self.blob(batch, "gone".to_string());
            self.files.insert(GONE.to_string(), id);
            // A repository with a policy file, as one made by the server or the web app has.
            let policy = self.blob(batch, RULES_FIRST.to_string());
            self.files.insert(".pyn/pyn.toml".to_string(), policy);
            let was = self.blob(batch, "numbered".to_string());
            self.files.insert(WAS.to_string(), was);
        } else {
            if n == 1 {
                self.files.remove(GONE);
                let policy = self.blob(batch, RULES.to_string());
                self.files.insert(".pyn/pyn.toml".to_string(), policy);
            }
            let path = if n == 2 {
                WAS.to_string()
            } else if edits_exclusive(n) {
                "Content/e00.umap".to_string()
            } else {
                shared_path((n - 1) % SHARED)
            };
            let id = self.blob(batch, format!("commit {n}"));
            self.files.insert(path, id);
        }
        self.commit(batch);
    }

    async fn push(&self, batch: Batch) -> Duration {
        let body = batch.pack.finish().unwrap();
        let uri = format!("{REPO}/push/packed");
        self.call("POST", &uri, pyn_pack::CONTENT_TYPE, body)
            .await
            .1
    }

    /// Locks `path` for a copy at the newest commit, as the CLI does.
    async fn lock(&self, path: &str) -> Duration {
        let body = json!({"path": path, "base_commit": self.head.map(|h| h.to_hex())});
        let uri = format!("{REPO}/checkout");
        self.call(
            "POST",
            &uri,
            "application/json",
            body.to_string().into_bytes(),
        )
        .await
        .1
    }

    async fn seed(&mut self, commits: usize) {
        let started = Instant::now();
        // The policy change is pushed by itself, under its lock.
        for _ in self.made..2 {
            if self.made > 0 {
                self.lock(".pyn/pyn.toml").await;
            }
            let mut batch = Batch::new();
            self.step(&mut batch);
            self.push(batch).await;
        }
        while self.made < commits {
            let end = commits.min(self.made + BATCH);
            if self.made > 0 && (self.made..end).any(edits_exclusive) {
                self.lock("Content/e00.umap").await;
            }
            let mut batch = Batch::new();
            while self.made < end {
                self.step(&mut batch);
            }
            self.push(batch).await;
            println!(
                "  {} of {commits} commits, {:.0?}",
                self.made,
                started.elapsed()
            );
        }
        let unindexed: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM commits c WHERE NOT EXISTS
             (SELECT 1 FROM commit_index i WHERE i.repo = c.repo AND i.commit_id = c.id)",
        )
        .fetch_one(self.store.pool())
        .await
        .unwrap();
        assert_eq!(unindexed, 0, "every seeded commit is indexed");
        // The planner sees the sizes a server's autovacuum would have shown it.
        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT format('%I.%I', schemaname, tablename) FROM pg_tables WHERE schemaname = current_schema()",
        )
        .fetch_all(self.store.pool())
        .await
        .unwrap();
        for table in tables {
            sqlx::query(sqlx::AssertSqlSafe(format!("VACUUM (ANALYZE) {table}")))
                .execute(self.store.pool())
                .await
                .unwrap();
        }
    }

    /// The history page cursor just after the commit `DEEP` commits from the first.
    fn deep_cursor(&self) -> String {
        let cursor = HistoryCursor {
            // Commits are numbered from 1.
            waiting: vec![DEEP as u64 + 1],
            below: None,
            after: Some(RepoPath::new(shared_path((DEEP - 1) % SHARED)).unwrap()),
        };
        cursor.encode().replace('/', "%2F")
    }

    async fn run(&mut self, op: Op, sample: usize) -> Duration {
        match op {
            Op::Get(uri) => {
                let uri = uri
                    .replace("{deep_cursor}", &self.deep_cursor())
                    .replace("{deep}", &self.deep.unwrap().to_hex());
                let uri = format!("{REPO}{uri}");
                self.call("GET", &uri, "application/json", Vec::new())
                    .await
                    .1
            }
            Op::Authors => {
                sqlx::query("DELETE FROM history_authors")
                    .execute(self.store.pool())
                    .await
                    .unwrap();
                let uri = format!("{REPO}/history/authors");
                self.call("GET", &uri, "application/json", Vec::new())
                    .await
                    .1
            }
            Op::Push => {
                let mut batch = Batch::new();
                for i in 0..3 {
                    let id = self.blob(&mut batch, format!("pushed {} {i}", self.made));
                    self.files.insert(shared_path(i * 37), id);
                }
                self.commit(&mut batch);
                self.push(batch).await
            }
            Op::Lock => {
                let path = format!("Content/e{:02}.umap", 1 + sample % (EXCLUSIVE - 1));
                let took = self.lock(&path).await;
                self.json(
                    "POST",
                    &format!("{REPO}/release"),
                    Some(&json!({"path": path})),
                )
                .await;
                took
            }
            Op::PushNew => {
                let mut batch = Batch::new();
                let id = self.blob(&mut batch, format!("new {}", self.made));
                self.files
                    .insert(format!("Content/new{}.umap", self.made), id);
                self.commit(&mut batch);
                self.push(batch).await
            }
            Op::LockBehind => {
                if sample == 0 {
                    let branch = json!({"name": "behind", "start": self.deep.unwrap().to_hex()});
                    self.json("POST", &format!("{REPO}/branches"), Some(&branch))
                        .await;
                }
                Box::pin(self.run(Op::Lock, sample)).await
            }
            Op::Merge => {
                let name = format!("merge-{}", self.made);
                let start = self.head.unwrap();
                let branch = json!({"name": name, "start": start.to_hex()});
                self.json("POST", &format!("{REPO}/branches"), Some(&branch))
                    .await;
                let path = format!("Content/e{:02}.umap", 1 + sample % (EXCLUSIVE - 1));
                let body = json!({"path": path, "branch": name, "base_commit": start.to_hex()});
                self.json("POST", &format!("{REPO}/checkout"), Some(&body))
                    .await;
                let mut batch = Batch::new();
                let id = self.blob(&mut batch, format!("merged {}", self.made));
                self.files.insert(path.clone(), id);
                self.commit(&mut batch);
                let uri = format!("{REPO}/push/packed?branch={name}");
                self.call(
                    "POST",
                    &uri,
                    pyn_pack::CONTENT_TYPE,
                    batch.pack.finish().unwrap(),
                )
                .await;
                let merge = json!({"source": name, "fast_forward": "never"});
                let (answer, took) = self
                    .call(
                        "POST",
                        &format!("{REPO}/merge"),
                        "application/json",
                        merge.to_string().into_bytes(),
                    )
                    .await;
                let answer: Value = serde_json::from_slice(&answer).unwrap();
                let commit = answer["commit"].as_str().unwrap();
                self.head = Some(ObjectId::from_hex(Algorithm::Sha256, commit).unwrap());
                took
            }
            Op::Upload => {
                let body = format!("uploaded {} {sample}", self.made).into_bytes();
                let uri = format!("{REPO}/objects");
                self.call("PUT", &uri, "application/octet-stream", body)
                    .await
                    .1
            }
        }
    }
}

fn edits_exclusive(commit: usize) -> bool {
    commit % 500 == 250
}

#[derive(Clone, Copy)]
enum Op {
    /// A read under the repository; `{deep}` and `{deep_cursor}` name the far back commit.
    Get(&'static str),
    /// The first read of the branch's authors, with no record kept.
    Authors,
    Push,
    Lock,
    /// A lock while another branch is at the far back commit.
    LockBehind,
    /// A push adding an exclusive file, without a lock, to a folder as old as the history.
    PushNew,
    Upload,
    /// A server merge into the default branch of a new branch that edits one exclusive file.
    Merge,
}

struct Case {
    name: &'static str,
    op: Op,
    /// Why the operation is known to grow with history; such a case is reported and not held to the allowance.
    grows: Option<&'static str>,
    /// The most it may take on the small history, for a cost per row that both histories share.
    under: Option<Duration>,
}

// Why a marked case grows (#1863, #2742, #2832).
const REMOVAL: &str = "follows first parents to the removal, in one query";
const AUTHORS: &str = "walks every commit until a record is kept";
const MERGE: &str = "follows first parents to the pointer of a file another branch has versioned";
const AFTER: &str = "walks from the tip down to the commit named";

/// A case with a reason drops it when fixed and is then held to the allowance.
fn case(name: &'static str, op: Op, grows: impl Into<Option<&'static str>>) -> Case {
    Case {
        name,
        op,
        grows: grows.into(),
        under: None,
    }
}

fn cases() -> Vec<Case> {
    use Op::{Authors, Get, Lock, LockBehind, Merge, Push, PushNew, Upload};
    vec![
        case("open the root folder", Get("/tree"), None),
        case("open a folder", Get("/tree?path=Source/m00"), None),
        case(
            "open a folder with a file numbered before it was shared",
            Get("/tree?path=Mixed"),
            None,
        ),
        case(
            "open a folder unchanged since the start",
            Get("/tree?path=Archive"),
            None,
        ),
        case(
            "open a recent file",
            Get("/content?path=Source/m00/f00.txt"),
            None,
        ),
        case(
            "open a file unchanged since the start",
            Get("/content?path=Archive/old00.txt"),
            None,
        ),
        case("history, first page", Get("/history?limit=20"), None),
        case(
            "history, far back",
            Get("/history?limit=20&before={deep_cursor}"),
            None,
        ),
        case("commits, first page", Get("/commits?limit=20"), None),
        Case {
            under: Some(Duration::from_millis(150)),
            ..case("commits, a page of 200", Get("/commits?limit=200"), None)
        },
        // Commit `DEEP` is numbered `DEEP + 1`.
        case(
            "commits, far back",
            Get("/commits?limit=20&before=w101"),
            None,
        ),
        case(
            "commits, after a far back commit",
            Get("/commits?limit=20&before={deep}"),
            AFTER,
        ),
        case(
            "file history, first page",
            Get("/history?limit=5&path=Source/m00/f00.txt"),
            None,
        ),
        // Both histories fill this page, from versions as far apart.
        case(
            "exclusive file history, first page",
            Get("/history?limit=2&path=Content/e00.umap"),
            None,
        ),
        case(
            "history of a file removed long ago",
            Get("/history?limit=5&path=Source/gone.txt"),
            REMOVAL,
        ),
        case("authors, first read", Authors, AUTHORS),
        case("push a change to three files", Push, None),
        case("lock a file", Lock, None),
        case("upload under a storage cap", Upload, None),
        case("list files", Get("/files?limit=200"), None),
        case("snapshot page", Get("/snapshot?limit=200"), None),
        case("repository summary", Get("/summary"), None),
        case("push a new exclusive file without a lock", PushNew, None),
        // These two are last, as the branches they make stay.
        case("lock a file with a branch behind", LockBehind, None),
        // Its branches would each send that lock's search down the history.
        case("merge a branch that edits an exclusive file", Merge, MERGE),
    ]
}

fn median(mut samples: Vec<Duration>) -> Duration {
    samples.sort_unstable();
    samples[samples.len() / 2]
}

fn size(name: &str, default: usize) -> usize {
    std::env::var(name).map_or(default, |v| v.parse().unwrap())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL and PYN_MEASURE=1"]
async fn reads_and_small_pushes_cost_the_same_on_a_long_history() {
    if std::env::var_os("PYN_MEASURE").is_none() {
        println!("skipped: set PYN_MEASURE=1");
        return;
    }
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    // Seeding commits hundreds of thousands of transactions: without this each waits for the disk, in both histories.
    let join = if url.contains('?') { '&' } else { '?' };
    let url = format!("{url}{join}options[synchronous_commit]=off");
    let (few, many) = (
        size("PYN_MEASURE_SMALL", SMALL),
        size("PYN_MEASURE_LARGE", LARGE),
    );
    let mut small = World::new(&url).await;
    small.seed(few).await;
    let mut large = World::new(&url).await;
    large.seed(many).await;

    println!("| operation | {few} commits | {many} commits | result |");
    println!("|---|---|---|---|");
    let mut failed = Vec::new();
    for case in cases() {
        let (mut a, mut b) = (Vec::new(), Vec::new());
        // Alternated, so that drift on the database falls on both; the first round only warms up.
        for sample in 0..=SAMPLES {
            let pair = (
                small.run(case.op, sample).await,
                large.run(case.op, sample).await,
            );
            if sample > 0 {
                a.push(pair.0);
                b.push(pair.1);
            }
        }
        let (a, b) = (median(a), median(b));
        let within = b <= a * RATIO + SLACK;
        let result = match (within, case.grows) {
            (true, None) => "same".to_string(),
            (false, None) => {
                failed.push(case.name);
                "GROWS".to_string()
            }
            (false, Some(why)) => format!("grows, known: {why}"),
            (true, Some(_)) => "marked as growing, within the allowance in this run".to_string(),
        };
        println!("| {} | {a:.1?} | {b:.1?} | {result} |", case.name);
        if case.under.is_some_and(|most| a > most) {
            failed.push(case.name);
        }
    }
    assert!(
        failed.is_empty(),
        "slower than {RATIO}x + {SLACK:?} on the long history, or than their ceiling: {failed:?}"
    );
}
