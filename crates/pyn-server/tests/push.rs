use crate::cred;
use cred::{Cred, WithCred};
use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use futures_util::StreamExt;
use http_body_util::BodyExt;
use pyn_core::commit_record::{TreeChange, tree_of};
use pyn_core::memory::{
    MemoryAccessStore, MemoryAuditStore, MemoryMetadataStore, MemoryObjectStore,
};
use pyn_core::{
    AccessConfig, AccessService, AuthProvider, FileMode, ObjectId, REPO_ALGORITHM,
    RegistrationMode, RepoPath, Repositories, Rules, SystemClock,
};
use pyn_object::{Algorithm, Kind, Signature, hash_object};
use pyn_proto as api;
use pyn_server::auth::{BearerAuth, DevHeaderAuth};
use pyn_server::request_limits::RequestLimits;
use pyn_server::{AppState, router_with};
use serde_json::json;
use tower::ServiceExt;

const PASSWORD: &str = "correct horse battery";
const RULES: &str = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\"]\n";
const T0: i64 = 1_790_000_000;

fn app() -> Router {
    app_with(Default::default())
}

fn app_with(limits: RequestLimits) -> Router {
    app_built(limits, None)
}

fn app_built(limits: RequestLimits, uploads: Option<(u32, u32)>) -> Router {
    let clock = Arc::new(SystemClock);
    let objects = Arc::new(pyn_core::ChunkedBackend::new(Arc::new(
        MemoryObjectStore::new(),
    )));
    let audit = Arc::new(MemoryAuditStore::new());
    let meta = Arc::new(MemoryMetadataStore::new());
    let access = Arc::new(
        AccessService::new(
            Arc::new(MemoryAccessStore::new()),
            clock.clone(),
            Arc::new(pyn_core::MemoryLimitEvents::new()),
        )
        .with_config(AccessConfig {
            registration: RegistrationMode::Open,
            access_mode: pyn_core::AccessMode::Public,
            require_email_verification: false,
            ..AccessConfig::default()
        })
        .with_registry(meta.clone())
        .with_audit(audit.clone()),
    );
    let mut repos = Repositories::new(
        meta,
        objects.clone(),
        audit,
        access.clone(),
        clock,
        Rules::from_toml(RULES).unwrap(),
    );
    if let Some((per_user, per_server)) = uploads {
        repos = repos.with_upload_limits(per_user, per_server);
    }
    let repos = Arc::new(repos);
    router_with(
        AppState {
            repos,
            objects,
            access: access.clone(),
            auth: Arc::new(BearerAuth { access }),
            dev_auth: Some(Arc::new(DevHeaderAuth) as Arc<dyn AuthProvider>),
            trusted_proxies: Default::default(),
            updates: None,
            storage: Default::default(),
            certificate: Default::default(),
            ready: Default::default(),
        },
        limits,
    )
}

struct Reply {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: Vec<u8>,
}

impl Reply {
    fn json<T: serde::de::DeserializeOwned>(&self) -> T {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&self.body)))
    }

    fn code(&self) -> String {
        self.json::<api::ErrorBody>().code
    }
}

async fn send(
    app: &Router,
    method: &str,
    uri: &str,
    token: &str,
    extra: Option<(&str, &str)>,
    body: Option<serde_json::Value>,
) -> Reply {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .cred(&Cred::bearer(token));
    if let Some((k, v)) = extra {
        b = b.header(k, v);
    }
    let req = match body {
        Some(j) => b
            .header("content-type", "application/json")
            .body(Body::from(j.to_string())),
        None => b.body(Body::empty()),
    }
    .unwrap();
    let r = app.clone().oneshot(req).await.unwrap();
    let (parts, body) = r.into_parts();
    Reply {
        status: parts.status,
        headers: parts.headers,
        body: body.collect().await.unwrap().to_bytes().to_vec(),
    }
}

async fn sign_up(app: &Router, name: &str) -> String {
    let body = json!({"username": name, "password": PASSWORD});
    for uri in ["/v1/register", "/v1/login"] {
        let req = Request::post(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let r = app.clone().oneshot(req).await.unwrap();
        if uri == "/v1/login" {
            let bytes = r.into_body().collect().await.unwrap().to_bytes();
            return serde_json::from_slice::<api::CreatedToken>(&bytes)
                .unwrap()
                .token;
        }
    }
    unreachable!()
}

/// `alice` owns `game`; `bob` can write and `rita` can only read.
struct World {
    app: Router,
    alice: String,
    bob: String,
    rita: String,
}

async fn world() -> World {
    world_on(app()).await
}

async fn world_on(app: Router) -> World {
    let alice = sign_up(&app, "alice").await;
    let bob = sign_up(&app, "bob").await;
    let rita = sign_up(&app, "rita").await;
    let r = send(
        &app,
        "POST",
        "/v1/repos",
        &alice,
        None,
        Some(json!({"starter_policy": false, "name": "game"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);
    for (who, role) in [("bob", "writer"), ("rita", "reader")] {
        let r = send(
            &app,
            "PUT",
            &format!("/v1/repos/alice/game/members/{who}"),
            &alice,
            None,
            Some(json!({"role": role})),
        )
        .await;
        assert_eq!(r.status, StatusCode::NO_CONTENT);
    }
    World {
        app,
        alice,
        bob,
        rita,
    }
}

async fn upload(w: &World, text: &str) -> ObjectId {
    let req = Request::put("/v1/repos/alice/game/objects")
        .cred(&Cred::bearer(&w.bob))
        .body(Body::from(text.to_string()))
        .unwrap();
    let r = w.app.clone().oneshot(req).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let bytes = r.into_body().collect().await.unwrap().to_bytes();
    let id = serde_json::from_slice::<api::PutObjectResponse>(&bytes)
        .unwrap()
        .content;
    ObjectId::from_hex(REPO_ALGORITHM, &id).unwrap()
}

/// A commit with its snapshot trees, as a client builds them.
struct Built {
    id: ObjectId,
    raw: Vec<u8>,
    trees: Vec<(ObjectId, Vec<u8>)>,
}

fn signed(name: &str, at: i64) -> Signature {
    Signature {
        name: name.as_bytes().to_vec(),
        email: format!("{name}@example.test").into_bytes(),
        time: at,
        offset_minutes: 0,
    }
}

fn build(
    files: &BTreeMap<&str, ObjectId>,
    parent: Option<ObjectId>,
    message: &str,
    n: i64,
) -> Built {
    build_with(files, parent.into_iter().collect(), message, n)
}

fn build_with(
    files: &BTreeMap<&str, ObjectId>,
    parents: Vec<ObjectId>,
    message: &str,
    n: i64,
) -> Built {
    let tree = tree_of(
        files
            .iter()
            .map(|(p, id)| TreeChange {
                path: RepoPath::from_stored(*p).unwrap(),
                mode: FileMode::Regular,
                id: *id,
                removed: false,
            })
            .collect(),
    )
    .unwrap();
    let raw = pyn_object::Commit {
        tree: tree.root,
        parents,
        author: signed("carol", T0 + n),
        committer: signed("carol", T0 + n),
        extra_headers: vec![],
        message: format!("{message}\n").into_bytes(),
    }
    .encode(Algorithm::Sha256)
    .unwrap();
    let id = hash_object(Algorithm::Sha256, Kind::Commit, &raw).unwrap();
    Built {
        id,
        raw,
        trees: tree.trees,
    }
}

fn object(id: &ObjectId, body: &[u8]) -> serde_json::Value {
    json!({"id": id.to_hex(), "data": STANDARD.encode(body)})
}

fn push_body(parts: &[&Built]) -> serde_json::Value {
    json!({
        "commits": parts.iter().map(|b| object(&b.id, &b.raw)).collect::<Vec<_>>(),
        "trees": parts
            .iter()
            .flat_map(|b| b.trees.iter())
            .map(|(id, body)| object(id, body))
            .collect::<Vec<_>>(),
    })
}

async fn push(w: &World, token: &str, body: serde_json::Value) -> Reply {
    send(
        &w.app,
        "POST",
        "/v1/repos/alice/game/push",
        token,
        None,
        Some(body),
    )
    .await
}

async fn commit_count(w: &World) -> usize {
    let r = send(
        &w.app,
        "GET",
        "/v1/repos/alice/game/commits",
        &w.alice,
        None,
        None,
    )
    .await;
    r.json::<api::CommitPage>().commits.len()
}

#[tokio::test]
async fn a_push_lands_commits_under_their_ids_and_audits_the_pusher() {
    let w = world().await;
    let a = upload(&w, "alpha").await;
    let first = build(&BTreeMap::from([("Source/a.txt", a)]), None, "first", 1);
    let b = upload(&w, "beta").await;
    let second = build(
        &BTreeMap::from([("Source/a.txt", a), ("Source/b.txt", b)]),
        Some(first.id),
        "second",
        2,
    );

    let r = push(&w, &w.bob, push_body(&[&first, &second])).await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let done: api::PushResponse = r.json();
    assert_eq!(done.branch, "main");
    assert_eq!(done.head, second.id.to_hex());
    // A first push lists no revision; the commit has them.
    assert!(done.revisions.is_empty());
    let r = send(
        &w.app,
        "GET",
        &format!("/v1/repos/alice/game/commits/{}", first.id.to_hex()),
        &w.alice,
        None,
        None,
    )
    .await;
    let made = r.json::<api::Commit>().revisions;
    assert!(made.len() == 1 && made.iter().all(|r| r.author == "bob"));

    let r = send(
        &w.app,
        "GET",
        &format!("/v1/repos/alice/game/commits/{}", second.id.to_hex()),
        &w.alice,
        None,
        None,
    )
    .await;
    let commit: api::Commit = r.json();
    assert_eq!(commit.parents, vec![first.id.to_hex()]);
    assert_eq!(commit.author.name, "carol");

    let r = send(
        &w.app,
        "GET",
        "/v1/repos/alice/game/audit",
        &w.alice,
        None,
        None,
    )
    .await;
    let page: api::AuditPage = r.json();
    let pushed: Vec<_> = page
        .entries
        .iter()
        .filter(|e| e.action == "checkin")
        .collect();
    assert_eq!(pushed.len(), 2);
    assert!(
        pushed
            .iter()
            .all(|e| e.actor == "bob" && e.detail.contains("(push)"))
    );
}

#[tokio::test]
async fn an_exclusive_path_in_a_push_needs_the_pushers_live_lock() {
    let w = world().await;
    let old = upload(&w, "old").await;
    let base = build(&BTreeMap::from([("Content/x.umap", old)]), None, "add", 1);
    let r = push(&w, &w.bob, push_body(&[&base])).await;
    assert_eq!(r.status, StatusCode::OK, "a new file needs no lock");
    let c = upload(&w, "map").await;
    let commit = build(
        &BTreeMap::from([("Content/x.umap", c)]),
        Some(base.id),
        "map",
        2,
    );

    let r = push(&w, &w.bob, push_body(&[&commit])).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::CONFLICT, "lock_required")
    );

    let lock = |token: String| {
        let app = w.app.clone();
        async move {
            send(
                &app,
                "POST",
                "/v1/repos/alice/game/checkout",
                &token,
                None,
                Some(json!({"path": "Content/x.umap", "base_revision": 1})),
            )
            .await
        }
    };
    assert_eq!(lock(w.alice.clone()).await.status, StatusCode::OK);
    let r = push(&w, &w.bob, push_body(&[&commit])).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::CONFLICT, "lock_held")
    );
    assert_eq!(commit_count(&w).await, 1);

    send(
        &w.app,
        "POST",
        "/v1/repos/alice/game/release",
        &w.alice,
        None,
        Some(json!({"path": "Content/x.umap"})),
    )
    .await;
    assert_eq!(lock(w.bob.clone()).await.status, StatusCode::OK);
    let r = push(&w, &w.bob, push_body(&[&commit])).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(commit_count(&w).await, 2);
}

#[tokio::test]
async fn a_push_must_extend_the_branch_and_a_refusal_leaves_nothing() {
    let w = world().await;
    let a = upload(&w, "alpha").await;
    let b = upload(&w, "beta").await;
    let first = build(&BTreeMap::from([("Source/a.txt", a)]), None, "first", 1);
    let rival = build(&BTreeMap::from([("Source/b.txt", b)]), None, "rival", 2);
    assert_eq!(
        push(&w, &w.bob, push_body(&[&first])).await.status,
        StatusCode::OK
    );

    let r = push(&w, &w.bob, push_body(&[&rival])).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::CONFLICT, "not_fast_forward")
    );
    assert_eq!(commit_count(&w).await, 1);

    let mut body = push_body(&[&build(
        &BTreeMap::from([("Source/a.txt", a), ("Source/b.txt", b)]),
        Some(first.id),
        "second",
        3,
    )]);
    body["commits"][0]["id"] = json!(rival.id.to_hex());
    let r = push(&w, &w.bob, body).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::BAD_REQUEST, "push_invalid")
    );

    let mut body = push_body(&[&rival]);
    body["commits"][0]["data"] = json!("not base64!");
    let r = push(&w, &w.bob, body).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_request")
    );

    let r = push(&w, &w.bob, json!({"commits": [], "trees": []})).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_request")
    );

    let r = send(
        &w.app,
        "POST",
        "/v1/repos/alice/game/push",
        &w.bob,
        None,
        Some(json!({"branch": "nope", "commits": push_body(&[&rival])["commits"], "trees": push_body(&[&rival])["trees"]})),
    )
    .await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::BAD_REQUEST, "push_invalid")
    );
    assert_eq!(commit_count(&w).await, 1);
}

#[tokio::test]
async fn a_push_to_an_unknown_branch_creates_it_and_says_so() {
    let w = world().await;
    let a = upload(&w, "alpha").await;
    let b = upload(&w, "beta").await;
    let first = build(&BTreeMap::from([("Source/a.txt", a)]), None, "first", 1);
    let second = build(
        &BTreeMap::from([("Source/a.txt", a), ("Source/b.txt", b)]),
        Some(first.id),
        "second",
        2,
    );
    assert_eq!(
        push(&w, &w.bob, push_body(&[&first])).await.status,
        StatusCode::OK
    );
    let mut body = push_body(&[&second]);
    body["branch"] = json!("feature");
    let r = push(&w, &w.bob, body).await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let raw: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(raw["created"], json!(true));
    let done: api::PushResponse = r.json();
    assert_eq!((done.branch.as_str(), done.created), ("feature", true));
    assert_eq!(done.head, second.id.to_hex());

    let r = push(&w, &w.bob, push_body(&[&first])).await;
    let raw: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
    assert!(raw.get("created").is_none(), "{raw}");

    let r = send(
        &w.app,
        "GET",
        "/v1/repos/alice/game/branches",
        &w.alice,
        None,
        None,
    )
    .await;
    assert!(String::from_utf8_lossy(&r.body).contains("feature"));
}

const A_EXCLUSIVE: &str = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Source/a.txt\"]\n";

#[tokio::test]
async fn a_push_with_a_git_short_name_component_is_refused_and_leaves_nothing() {
    let w = world().await;
    let a = upload(&w, "alpha").await;
    for path in ["Source/GIT~1/a.txt", "git~12/a.txt", "Source/.GIT/a.txt"] {
        let bad = build(&BTreeMap::from([(path, a)]), None, "bad", 1);
        let r = push(&w, &w.bob, push_body(&[&bad])).await;
        assert_eq!(
            (r.status, r.code().as_str()),
            (StatusCode::BAD_REQUEST, "invalid_path"),
            "{path}"
        );
    }
    assert_eq!(commit_count(&w).await, 0);
    let ok = build(&BTreeMap::from([("Source/git~x/a.txt", a)]), None, "ok", 2);
    assert_eq!(
        push(&w, &w.bob, push_body(&[&ok])).await.status,
        StatusCode::OK
    );
}

async fn checkout(w: &World, token: &str, path: &str, base: serde_json::Value) -> StatusCode {
    send(
        &w.app,
        "POST",
        "/v1/repos/alice/game/checkout",
        token,
        None,
        Some(json!({"path": path, "base_revision": base})),
    )
    .await
    .status
}

fn branch_body(branch: &str, body: serde_json::Value) -> serde_json::Value {
    let mut body = body;
    body["branch"] = json!(branch);
    body
}

#[tokio::test]
async fn a_push_deletes_a_shared_path() {
    let w = world().await;
    let (a, b) = (upload(&w, "alpha").await, upload(&w, "beta").await);
    let both = BTreeMap::from([("Source/a.txt", a), ("Source/dir/b.txt", b)]);
    let first = build(&both, None, "first", 1);
    assert_eq!(
        push(&w, &w.bob, push_body(&[&first])).await.status,
        StatusCode::OK
    );

    let only_a = BTreeMap::from([("Source/a.txt", a)]);
    let gone = build(&only_a, Some(first.id), "remove dir", 2);
    let r = push(&w, &w.bob, push_body(&[&gone])).await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let done: api::PushResponse = r.json();
    assert_eq!(done.revisions.len(), 1);
    let rev = &done.revisions[0];
    assert!(rev.deleted && rev.path == "Source/dir/b.txt");
    assert_eq!((rev.id, rev.base), (None, None));
    assert!(done.stranded.is_empty());

    let r = send(
        &w.app,
        "GET",
        "/v1/repos/alice/game/snapshot",
        &w.alice,
        None,
        None,
    )
    .await;
    let snap: api::SnapshotPage = r.json();
    let paths: Vec<_> = snap.entries.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(paths, ["Source/a.txt"]);

    let r = send(
        &w.app,
        "GET",
        "/v1/repos/alice/game/audit",
        &w.alice,
        None,
        None,
    )
    .await;
    let page: api::AuditPage = r.json();
    assert!(
        page.entries
            .iter()
            .any(|e| e.action == "delete" && e.detail.contains("(push)"))
    );
}

#[tokio::test]
async fn a_policy_commit_on_the_default_branch_is_applied_and_an_invalid_one_refused_whole() {
    let w = world().await;
    let a = upload(&w, "alpha").await;
    let b = upload(&w, "beta").await;
    let base = build(&BTreeMap::from([("Source/a.txt", a)]), None, "base", 1);
    assert_eq!(
        push(&w, &w.bob, push_body(&[&base])).await.status,
        StatusCode::OK
    );

    let bad = upload(&w, "this is not [valid toml").await;
    let files = BTreeMap::from([
        ("Source/a.txt", a),
        ("Source/b.txt", b),
        (".pyn/pyn.toml", bad),
    ]);
    let invalid = build(&files, Some(base.id), "bad policy", 2);
    let r = push(&w, &w.alice, push_body(&[&invalid])).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_rules")
    );
    assert_eq!(commit_count(&w).await, 1);

    let policy = upload(&w, A_EXCLUSIVE).await;
    let files = BTreeMap::from([
        ("Source/a.txt", a),
        ("Source/b.txt", b),
        (".pyn/pyn.toml", policy),
    ]);
    let good = build(&files, Some(base.id), "policy", 3);
    let r = push(&w, &w.bob, push_body(&[&good])).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::FORBIDDEN, "forbidden"),
        "a writer cannot change the policy"
    );
    let r = push(&w, &w.alice, push_body(&[&good])).await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let done: api::PushResponse = r.json();
    assert_eq!(done.revisions.len(), 2);

    // The new policy is in force: a.txt now needs a lock.
    let edit = upload(&w, "alpha 2").await;
    let files = BTreeMap::from([
        ("Source/a.txt", edit),
        ("Source/b.txt", b),
        (".pyn/pyn.toml", policy),
    ]);
    let r = send(
        &w.app,
        "GET",
        "/v1/repos/alice/game/snapshot",
        &w.alice,
        None,
        None,
    )
    .await;
    let head = r.json::<api::SnapshotPage>().commit.unwrap();
    let after = build(
        &files,
        Some(ObjectId::from_hex(REPO_ALGORITHM, &head).unwrap()),
        "edit a",
        4,
    );
    let r = push(&w, &w.bob, push_body(&[&after])).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::CONFLICT, "lock_required")
    );
}

#[tokio::test]
async fn a_policy_push_reports_the_versions_it_strands() {
    let w = world().await;
    let a = upload(&w, "alpha").await;
    let base = build(&BTreeMap::from([("Source/a.txt", a)]), None, "base", 1);
    assert_eq!(
        push(&w, &w.bob, push_body(&[&base])).await.status,
        StatusCode::OK
    );
    let r = send(
        &w.app,
        "POST",
        "/v1/repos/alice/game/branches",
        &w.bob,
        None,
        Some(json!({"name": "feature"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let edit = upload(&w, "alpha on feature").await;
    let feature = build(
        &BTreeMap::from([("Source/a.txt", edit)]),
        Some(base.id),
        "feature edit",
        2,
    );
    let r = push(&w, &w.bob, branch_body("feature", push_body(&[&feature]))).await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );

    let policy = upload(&w, A_EXCLUSIVE).await;
    let files = BTreeMap::from([("Source/a.txt", a), (".pyn/pyn.toml", policy)]);
    let commit = build(&files, Some(base.id), "policy", 3);
    let r = push(&w, &w.alice, push_body(&[&commit])).await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let done: api::PushResponse = r.json();
    assert_eq!(done.stranded.len(), 1);
    let v = &done.stranded[0];
    assert_eq!(
        (v.path.as_str(), v.branch.as_str(), v.author.as_str()),
        ("Source/a.txt", "feature", "bob")
    );
    assert!(v.conversion.is_some());
    assert_eq!(v.commit, feature.id.to_hex());
}

/// A body that records whether anyone polled it.
fn watched_body(polled: Arc<std::sync::atomic::AtomicBool>) -> Body {
    let chunks = futures_util::stream::iter(0..1024).map(move |_| {
        polled.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok::<_, std::io::Error>(axum::body::Bytes::from(vec![b' '; 1 << 20]))
    });
    Body::from_stream(chunks)
}

#[tokio::test]
async fn a_push_body_is_not_read_before_the_caller_is_authorized() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let w = world().await;
    let cases = [
        ("pyn_unknown", "alice/game", StatusCode::UNAUTHORIZED),
        (w.rita.as_str(), "alice/game", StatusCode::FORBIDDEN),
        (w.rita.as_str(), "alice/nothing", StatusCode::NOT_FOUND),
    ];
    for (token, repo, want) in cases {
        let polled = Arc::new(AtomicBool::new(false));
        let req = Request::post(format!("/v1/repos/{repo}/push"))
            .cred(&Cred::bearer(token))
            .header("content-type", "application/json")
            .body(watched_body(polled.clone()))
            .unwrap();
        let r = w.app.clone().oneshot(req).await.unwrap();
        assert_eq!(r.status(), want, "{token} {repo}");
        assert!(!polled.load(Ordering::SeqCst), "{token} {repo}: body read");
    }
}

#[tokio::test]
async fn an_authorized_push_over_the_body_limit_is_refused_and_a_malformed_one_is_invalid() {
    let w = world().await;
    let polled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let req = Request::post("/v1/repos/alice/game/push")
        .cred(&Cred::bearer(&w.bob))
        .body(watched_body(polled))
        .unwrap();
    let r = w.app.clone().oneshot(req).await.unwrap();
    assert_eq!(r.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let r = push(&w, &w.bob, json!({"commits": "no"})).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_request")
    );
}

#[tokio::test]
async fn a_blob_is_served_by_id_with_ranges_to_readers_of_its_repository_only() {
    let w = world().await;
    let a = upload(&w, "hello world").await;
    let uri = format!("/v1/repos/alice/game/objects/{}", a.to_hex());

    let r = send(&w.app, "GET", &uri, &w.rita, None, None).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::NOT_FOUND, "object_not_found")
    );

    let commit = build(&BTreeMap::from([("Source/a.txt", a)]), None, "first", 1);
    assert_eq!(
        push(&w, &w.bob, push_body(&[&commit])).await.status,
        StatusCode::OK
    );

    let r = send(&w.app, "GET", &uri, &w.rita, None, None).await;
    assert_eq!(
        (r.status, r.body.as_slice()),
        (StatusCode::OK, &b"hello world"[..])
    );
    assert_eq!(r.headers[api::CONTENT_HASH_HEADER], a.to_hex());
    assert_eq!(r.headers["accept-ranges"], "bytes");

    let r = send(
        &w.app,
        "GET",
        &uri,
        &w.rita,
        Some(("range", "bytes=6-")),
        None,
    )
    .await;
    assert_eq!(
        (r.status, r.body.as_slice()),
        (StatusCode::PARTIAL_CONTENT, &b"world"[..])
    );
    assert_eq!(r.headers["content-range"], "bytes 6-10/11");
    let r = send(
        &w.app,
        "GET",
        &uri,
        &w.rita,
        Some(("range", "bytes=50-")),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(r.headers["content-range"], "bytes */11");

    let r = send(
        &w.app,
        "GET",
        "/v1/repos/alice/game/objects/not-an-id",
        &w.rita,
        None,
        None,
    )
    .await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_request")
    );

    let eve = sign_up(&w.app, "eve").await;
    let r = send(
        &w.app,
        "POST",
        "/v1/repos",
        &eve,
        None,
        Some(json!({"starter_policy": false, "name": "mine"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let r = send(
        &w.app,
        "GET",
        &format!("/v1/repos/eve/mine/objects/{}", a.to_hex()),
        &eve,
        None,
        None,
    )
    .await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::NOT_FOUND, "object_not_found")
    );
    let r = send(&w.app, "GET", &uri, &eve, None, None).await;
    assert_eq!(
        r.status,
        StatusCode::NOT_FOUND,
        "a private repository does not exist to eve"
    );
}

async fn fetch(w: &World, token: &str, body: serde_json::Value) -> Reply {
    send(
        &w.app,
        "POST",
        "/v1/repos/alice/game/fetch",
        token,
        None,
        Some(body),
    )
    .await
}

fn fetched(r: &Reply) -> api::FetchResponse {
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    r.json()
}

fn fetched_ids(page: &api::FetchResponse) -> Vec<String> {
    page.commits.iter().map(|c| c.id.clone()).collect()
}

/// Two commits over nested folders, pushed by bob.
async fn two_commits(w: &World) -> (Built, Built) {
    let (a, b, c) = (
        upload(w, "alpha").await,
        upload(w, "beta").await,
        upload(w, "gamma").await,
    );
    let first = build(
        &BTreeMap::from([("Source/a.txt", a), ("Docs/b.txt", b)]),
        None,
        "first",
        1,
    );
    let second = build(
        &BTreeMap::from([("Source/a.txt", c), ("Docs/b.txt", b)]),
        Some(first.id),
        "second",
        2,
    );
    assert_eq!(
        push(w, &w.bob, push_body(&[&first, &second])).await.status,
        StatusCode::OK
    );
    (first, second)
}

#[tokio::test]
async fn a_fetch_lists_commits_with_their_pointers_and_trees_and_honours_haves() {
    let w = world().await;
    let (first, second) = two_commits(&w).await;

    let page = fetched(&fetch(&w, &w.rita, json!({})).await);
    assert_eq!(fetched_ids(&page), [first.id.to_hex(), second.id.to_hex()]);
    assert_eq!(page.next, None);
    assert_eq!(
        (page.refs[0].branch.as_str(), page.refs[0].head.clone()),
        ("main", Some(second.id.to_hex()))
    );
    let bytes = STANDARD.decode(&page.commits[1].data).unwrap();
    assert_eq!(bytes, second.raw);
    let tree_ids: Vec<_> = page.commits.iter().map(|c| c.trees.len()).collect();
    assert_eq!(tree_ids, [3, 2]);
    for t in page.commits.iter().flat_map(|c| &c.trees) {
        let body = STANDARD.decode(&t.data).unwrap();
        let id = hash_object(Algorithm::Sha256, Kind::Tree, &body).unwrap();
        assert_eq!(id.to_hex(), t.id);
    }
    // A shared path has no revision to point at.
    assert!(page.commits[1].pointers.is_empty());

    let stray = "0".repeat(64);
    let page = fetched(
        &fetch(
            &w,
            &w.rita,
            json!({"branches": ["main"], "haves": [first.id.to_hex(), stray]}),
        )
        .await,
    );
    assert_eq!(fetched_ids(&page), [second.id.to_hex()]);
    let page = fetched(&fetch(&w, &w.rita, json!({"haves": [second.id.to_hex()]})).await);
    assert!(page.commits.is_empty());
}

#[tokio::test]
async fn a_fetch_pages_with_an_opaque_cursor_and_a_server_cap() {
    let w = world().await;
    let (first, second) = two_commits(&w).await;
    let one = fetched(&fetch(&w, &w.rita, json!({"limit": 1})).await);
    assert_eq!(fetched_ids(&one), [first.id.to_hex()]);
    let cursor = one.next.expect("more to come");
    let rest = fetched(&fetch(&w, &w.rita, json!({"cursor": cursor, "limit": 1})).await);
    assert_eq!(fetched_ids(&rest), [second.id.to_hex()]);
    assert_eq!(rest.next, None);

    let r = fetch(&w, &w.rita, json!({"cursor": "garbage"})).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_request")
    );
    let page = fetched(&fetch(&w, &w.rita, json!({"limit": 1_000_000})).await);
    assert_eq!(page.commits.len(), 2);
    let r = fetch(&w, &w.rita, json!({"limit": 0})).await;
    assert_eq!(fetched(&r).commits.len(), 1, "a zero limit still pages");
}

#[tokio::test]
async fn a_fetch_carries_the_pointers_a_merge_commit_adopted() {
    let w = world().await;
    let c1 = upload(&w, "v1").await;
    let lock = |token: String, base: serde_json::Value| {
        let app = w.app.clone();
        async move {
            send(
                &app,
                "POST",
                "/v1/repos/alice/game/checkout",
                &token,
                None,
                Some(json!({"path": "Content/x.umap", "base_revision": base})),
            )
            .await
        }
    };
    assert_eq!(
        lock(w.bob.clone(), json!(null)).await.status,
        StatusCode::OK
    );
    let base = build(&BTreeMap::from([("Content/x.umap", c1)]), None, "v1", 1);
    assert_eq!(
        push(&w, &w.bob, push_body(&[&base])).await.status,
        StatusCode::OK
    );
    let r = send(
        &w.app,
        "POST",
        "/v1/repos/alice/game/branches",
        &w.alice,
        None,
        Some(json!({"name": "feature"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(lock(w.bob.clone(), json!(1)).await.status, StatusCode::OK);
    let c2 = upload(&w, "v2").await;
    let side = build(
        &BTreeMap::from([("Content/x.umap", c2)]),
        Some(base.id),
        "v2",
        2,
    );
    let mut body = push_body(&[&side]);
    body["branch"] = json!("feature");
    assert_eq!(push(&w, &w.bob, body).await.status, StatusCode::OK);
    let other = upload(&w, "other").await;
    let main2 = build(
        &BTreeMap::from([("Content/x.umap", c1), ("Source/o.txt", other)]),
        Some(base.id),
        "other",
        3,
    );
    assert_eq!(
        push(&w, &w.bob, push_body(&[&main2])).await.status,
        StatusCode::OK
    );
    let r = send(
        &w.app,
        "POST",
        "/v1/repos/alice/game/merge",
        &w.alice,
        None,
        Some(json!({"source": "feature", "target": "main"})),
    )
    .await;
    let merged: api::MergeReport = r.json();
    let merge_id = merged.commit.unwrap();

    let page = fetched(&fetch(&w, &w.rita, json!({"branches": ["main"]})).await);
    assert_eq!(page.commits.len(), 4);
    let last = page.commits.last().unwrap();
    assert_eq!(last.id, merge_id);
    let at = |id: &str| page.commits.iter().position(|c| c.id == id).unwrap();
    assert!(at(&side.id.to_hex()) < at(&merge_id) && at(&main2.id.to_hex()) < at(&merge_id));
    assert_eq!(
        last.pointers
            .iter()
            .map(|r| (r.path.as_str(), r.id.unwrap()))
            .collect::<Vec<_>>(),
        [("Content/x.umap", 2)]
    );

    let page = fetched(
        &fetch(
            &w,
            &w.rita,
            json!({"branches": ["main"], "haves": [side.id.to_hex()]}),
        )
        .await,
    );
    assert_eq!(page.commits.len(), 2, "main's own commit and the merge");
}

#[tokio::test]
async fn a_fetch_of_an_unknown_branch_is_branch_not_found() {
    let w = world().await;
    let r = fetch(&w, &w.rita, json!({"branches": ["nope"]})).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::NOT_FOUND, "branch_not_found")
    );
    let r = fetch(&w, &w.rita, json!({"haves": ["not-an-id"]})).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_request")
    );
}

#[tokio::test]
async fn a_fetch_follows_the_repositorys_read_access() {
    let w = world().await;
    let (first, _) = two_commits(&w).await;
    let anonymous = || {
        Request::post("/v1/repos/alice/game/fetch")
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap()
    };
    let r = w.app.clone().oneshot(anonymous()).await.unwrap();
    assert_eq!(
        r.status(),
        StatusCode::NOT_FOUND,
        "a private repository does not exist to a stranger"
    );

    let eve = sign_up(&w.app, "eve").await;
    let r = fetch(&w, &eve, json!({})).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    let r = send(
        &w.app,
        "PATCH",
        "/v1/repos/alice/game",
        &w.alice,
        None,
        Some(json!({"visibility": "public"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let r = w.app.clone().oneshot(anonymous()).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let bytes = r.into_body().collect().await.unwrap().to_bytes();
    let page: api::FetchResponse = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(page.commits[0].id, first.id.to_hex());
    assert_eq!(fetched(&fetch(&w, &eve, json!({})).await).commits.len(), 2);
}

async fn lock(w: &World, token: &str, path: &str, base: serde_json::Value) -> StatusCode {
    checkout(w, token, path, base).await
}

#[tokio::test]
async fn a_rejected_push_is_resolved_by_pushing_a_merge_commit() {
    let w = world().await;
    let (a0, b0, x0) = (
        upload(&w, "a0").await,
        upload(&w, "b0").await,
        upload(&w, "x0").await,
    );
    let all = BTreeMap::from([
        ("Source/a.txt", a0),
        ("Source/b.txt", b0),
        ("Content/x.umap", x0),
    ]);
    let base = build(&all, None, "base", 1);
    assert_eq!(
        lock(&w, &w.alice, "Content/x.umap", json!(null)).await,
        StatusCode::OK
    );
    assert_eq!(
        push(&w, &w.alice, push_body(&[&base])).await.status,
        StatusCode::OK
    );

    let (b1, x1) = (upload(&w, "b1").await, upload(&w, "x1").await);
    let theirs = BTreeMap::from([
        ("Source/a.txt", a0),
        ("Source/b.txt", b1),
        ("Content/x.umap", x1),
    ]);
    let server = build(&theirs, Some(base.id), "server", 2);
    assert_eq!(
        lock(&w, &w.bob, "Content/x.umap", json!(1)).await,
        StatusCode::OK
    );
    assert_eq!(
        push(&w, &w.bob, push_body(&[&server])).await.status,
        StatusCode::OK
    );

    let a1 = upload(&w, "a1").await;
    let ours = BTreeMap::from([
        ("Source/a.txt", a1),
        ("Source/b.txt", b0),
        ("Content/x.umap", x0),
    ]);
    let local = build(&ours, Some(base.id), "local", 3);
    let r = push(&w, &w.alice, push_body(&[&local])).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::CONFLICT, "not_fast_forward")
    );

    let merged = BTreeMap::from([
        ("Source/a.txt", a1),
        ("Source/b.txt", b1),
        ("Content/x.umap", x1),
    ]);
    let merge = build_with(&merged, vec![local.id, server.id], "Merge", 4);
    let r = push(&w, &w.alice, push_body(&[&local, &merge])).await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let done: api::PushResponse = r.json();
    assert_eq!(done.head, merge.id.to_hex());
    assert_eq!(commit_count(&w).await, 4);

    let page = fetched(&fetch(&w, &w.rita, json!({"branches": ["main"]})).await);
    let last = page.commits.last().unwrap();
    assert_eq!(last.id, merge.id.to_hex());
    assert_eq!(
        last.pointers
            .iter()
            .map(|r| (r.path.as_str(), r.id.unwrap()))
            .collect::<Vec<_>>(),
        [("Content/x.umap", 2)]
    );
}

#[tokio::test]
async fn a_pushed_merge_of_diverged_exclusive_pointers_needs_a_resolution_under_the_lock() {
    let w = world().await;
    let (a0, x0) = (upload(&w, "a0").await, upload(&w, "x0").await);
    let all = BTreeMap::from([("Source/a.txt", a0), ("Content/x.umap", x0)]);
    let base = build(&all, None, "base", 1);
    assert_eq!(
        lock(&w, &w.alice, "Content/x.umap", json!(null)).await,
        StatusCode::OK
    );
    assert_eq!(
        push(&w, &w.alice, push_body(&[&base])).await.status,
        StatusCode::OK
    );
    let r = send(
        &w.app,
        "POST",
        "/v1/repos/alice/game/branches",
        &w.alice,
        None,
        Some(json!({"name": "feature"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);

    let x_feature = upload(&w, "x feature").await;
    let side = build(
        &BTreeMap::from([("Source/a.txt", a0), ("Content/x.umap", x_feature)]),
        Some(base.id),
        "feature x",
        2,
    );
    assert_eq!(
        lock(&w, &w.bob, "Content/x.umap", json!(1)).await,
        StatusCode::OK
    );
    assert_eq!(
        push(&w, &w.bob, branch_body("feature", push_body(&[&side])))
            .await
            .status,
        StatusCode::OK
    );
    let x_main = upload(&w, "x main").await;
    let main = build(
        &BTreeMap::from([("Source/a.txt", a0), ("Content/x.umap", x_main)]),
        Some(base.id),
        "main x",
        3,
    );
    assert_eq!(
        lock(&w, &w.alice, "Content/x.umap", json!(1)).await,
        StatusCode::OK
    );
    assert_eq!(
        push(&w, &w.alice, push_body(&[&main])).await.status,
        StatusCode::OK
    );

    let keep = build_with(
        &BTreeMap::from([("Source/a.txt", a0), ("Content/x.umap", x_main)]),
        vec![main.id, side.id],
        "keep main's",
        4,
    );
    let r = push(&w, &w.alice, push_body(&[&keep])).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::CONFLICT, "merge_conflict")
    );
    assert_eq!(commit_count(&w).await, 2);

    let chosen = upload(&w, "x chosen").await;
    let resolved = build_with(
        &BTreeMap::from([("Source/a.txt", a0), ("Content/x.umap", chosen)]),
        vec![main.id, side.id],
        "resolve",
        5,
    );
    let r = push(&w, &w.alice, push_body(&[&resolved])).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::CONFLICT, "lock_required")
    );

    assert_eq!(
        lock(&w, &w.alice, "Content/x.umap", json!(3)).await,
        StatusCode::OK
    );
    let r = push(&w, &w.alice, push_body(&[&resolved])).await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let done: api::PushResponse = r.json();
    assert_eq!(done.revisions.len(), 1);
    assert_eq!(
        (done.revisions[0].id.unwrap(), done.revisions[0].base),
        (4, Some(3))
    );
}

#[tokio::test]
async fn a_merge_commit_naming_an_unknown_parent_or_three_parents_is_refused() {
    let w = world().await;
    let a0 = upload(&w, "a0").await;
    let files = BTreeMap::from([("Source/a.txt", a0)]);
    let base = build(&files, None, "base", 1);
    assert_eq!(
        push(&w, &w.bob, push_body(&[&base])).await.status,
        StatusCode::OK
    );
    let a1 = upload(&w, "a1").await;
    let next = BTreeMap::from([("Source/a.txt", a1)]);
    let stranger = build(&files, None, "elsewhere", 9);
    let lost = build_with(&next, vec![base.id, stranger.id], "lost", 2);
    let r = push(&w, &w.bob, push_body(&[&lost])).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::BAD_REQUEST, "push_invalid")
    );
    let octopus = build_with(&next, vec![base.id, stranger.id, lost.id], "octopus", 3);
    let r = push(&w, &w.bob, push_body(&[&octopus])).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, "push_unsupported")
    );
    assert_eq!(commit_count(&w).await, 1);
}

fn pack(build: impl FnOnce(&mut pyn_pack::PackWriter<Vec<u8>>)) -> Vec<u8> {
    let mut w = pyn_pack::PackWriter::new(Vec::new()).unwrap();
    build(&mut w);
    w.finish().unwrap()
}

/// A packed push of `blobs` and the commits with their trees.
fn packed(blobs: &[&str], parts: &[&Built]) -> Vec<u8> {
    use pyn_pack::FrameKind;
    pack(|w| {
        for b in blobs {
            w.object(FrameKind::Blob, b.as_bytes()).unwrap();
        }
        for part in parts {
            for (_, tree) in &part.trees {
                w.object(FrameKind::Tree, tree).unwrap();
            }
            w.object(FrameKind::Commit, &part.raw).unwrap();
        }
    })
}

fn blob_id(text: &[u8]) -> ObjectId {
    hash_object(Algorithm::Sha256, Kind::Blob, text).unwrap()
}

async fn send_bytes(w: &World, token: &str, uri: &str, body: Vec<u8>) -> Reply {
    let req = Request::post(uri)
        .cred(&Cred::bearer(token))
        .header("content-type", pyn_pack::CONTENT_TYPE)
        .body(Body::from(body))
        .unwrap();
    let r = w.app.clone().oneshot(req).await.unwrap();
    let (parts, body) = r.into_parts();
    Reply {
        status: parts.status,
        headers: parts.headers,
        body: body.collect().await.unwrap().to_bytes().to_vec(),
    }
}

async fn push_packed(w: &World, token: &str, body: Vec<u8>) -> Reply {
    send_bytes(w, token, "/v1/repos/alice/game/push/packed", body).await
}

async fn fetch_packed(w: &World, token: &str, body: serde_json::Value) -> Reply {
    send(
        &w.app,
        "POST",
        "/v1/repos/alice/game/fetch/packed",
        token,
        None,
        Some(body),
    )
    .await
}

fn frames(r: &Reply) -> (api::PackedFetchMeta, Vec<pyn_pack::Frame>) {
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    assert_eq!(r.headers["content-type"], pyn_pack::CONTENT_TYPE);
    let mut all: Vec<_> = pyn_pack::PackReader::new(r.body.as_slice(), 1 << 30)
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let meta = all.remove(0);
    assert_eq!(meta.kind, pyn_pack::FrameKind::Meta);
    (serde_json::from_slice(&meta.body).unwrap(), all)
}

fn of_kind(frames: &[pyn_pack::Frame], kind: pyn_pack::FrameKind) -> Vec<ObjectId> {
    frames
        .iter()
        .filter(|f| f.kind == kind)
        .map(|f| f.object_id())
        .collect()
}

#[tokio::test]
async fn the_capabilities_advertise_packed_transfer() {
    let w = world().await;
    let req = Request::get("/v1/capabilities")
        .body(Body::empty())
        .unwrap();
    let r = w.app.clone().oneshot(req).await.unwrap();
    let bytes = r.into_body().collect().await.unwrap().to_bytes();
    let caps: api::ServerCapabilities = serde_json::from_slice(&bytes).unwrap();
    assert!(caps.packed_transfer);
}

#[tokio::test]
async fn a_packed_push_stores_its_blobs_and_lands_its_commits_as_one_push() {
    let w = world().await;
    let first = build(
        &BTreeMap::from([("Source/a.txt", blob_id(b"alpha"))]),
        None,
        "first",
        1,
    );
    let second = build(
        &BTreeMap::from([
            ("Source/a.txt", blob_id(b"alpha")),
            ("Docs/b.txt", blob_id(b"beta")),
        ]),
        Some(first.id),
        "second",
        2,
    );
    let r = push_packed(&w, &w.bob, packed(&["alpha", "beta"], &[&first, &second])).await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let done: api::PushResponse = r.json();
    assert_eq!(done.head, second.id.to_hex());
    // A first push lists no revision; the commit has them.
    assert!(done.revisions.is_empty());
    let r = send(
        &w.app,
        "GET",
        &format!("/v1/repos/alice/game/commits/{}", first.id.to_hex()),
        &w.alice,
        None,
        None,
    )
    .await;
    let made = r.json::<api::Commit>().revisions;
    assert!(made.len() == 1 && made.iter().all(|r| r.author == "bob"));
    let r = send(
        &w.app,
        "GET",
        &format!("/v1/repos/alice/game/objects/{}", blob_id(b"beta").to_hex()),
        &w.rita,
        None,
        None,
    )
    .await;
    assert_eq!(r.body, b"beta");

    let third = build(
        &BTreeMap::from([("Source/a.txt", blob_id(b"gamma"))]),
        Some(second.id),
        "third",
        3,
    );
    let r = send_bytes(
        &w,
        &w.bob,
        "/v1/repos/alice/game/push/packed?branch=side",
        packed(&["gamma"], &[&third]),
    )
    .await;
    let side: api::PushResponse = r.json();
    assert!(side.created);
    assert_eq!(side.branch, "side");
}

#[tokio::test]
async fn a_packed_push_assembles_a_large_file_from_its_chunks() {
    use pyn_pack::FrameKind;
    use sha2::Digest;
    let w = world().await;
    let mut seed = 1546u64;
    let content: Vec<u8> = (0..6_000_000)
        .map(|_| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 56) as u8
        })
        .collect();
    let mut chunks = Vec::new();
    let mut rest = content.as_slice();
    while !rest.is_empty() {
        let (piece, tail) = rest.split_at(pyn_chunk::cut_point(rest));
        chunks.push(piece.to_vec());
        rest = tail;
    }
    assert!(chunks.len() > 1);
    let digests: Vec<ObjectId> = chunks
        .iter()
        .map(|c| ObjectId::from_bytes(Algorithm::Sha256, &sha2::Sha256::digest(c)).unwrap())
        .collect();
    let id = blob_id(&content);
    let commit = build(&BTreeMap::from([("Source/big.bin", id)]), None, "big", 1);
    let body = |assemble_as: ObjectId| {
        pack(|w| {
            for c in &chunks {
                w.object(FrameKind::Chunk, c).unwrap();
            }
            w.assemble(&assemble_as, &digests).unwrap();
            for (_, tree) in &commit.trees {
                w.object(FrameKind::Tree, tree).unwrap();
            }
            w.object(FrameKind::Commit, &commit.raw).unwrap();
        })
    };
    let r = push_packed(&w, &w.bob, body(blob_id(b"other"))).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::BAD_REQUEST, "push_invalid")
    );
    assert_eq!(commit_count(&w).await, 0);

    let r = push_packed(&w, &w.bob, body(id)).await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let r = send(
        &w.app,
        "GET",
        &format!("/v1/repos/alice/game/objects/{}", id.to_hex()),
        &w.rita,
        None,
        None,
    )
    .await;
    assert!(r.body == content);
}

#[tokio::test]
async fn a_packed_push_is_refused_whole_for_a_bad_frame_a_bad_body_or_the_usual_checks() {
    use pyn_pack::FrameKind;
    let w = world().await;
    let commit = build(
        &BTreeMap::from([("Source/a.txt", blob_id(b"alpha"))]),
        None,
        "first",
        1,
    );
    let r = push_packed(&w, &w.bob, b"{\"commits\": []}".to_vec()).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_request")
    );
    let mut cut = packed(&["alpha"], &[&commit]);
    cut.truncate(cut.len() - 4);
    let r = push_packed(&w, &w.bob, cut).await;
    assert_eq!(r.code(), "invalid_request");
    let r = push_packed(&w, &w.bob, packed(&[], &[&commit])).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::BAD_REQUEST, "object_missing")
    );
    let r = push_packed(
        &w,
        &w.bob,
        pack(|w| {
            w.object(FrameKind::Meta, b"{}").unwrap();
        }),
    )
    .await;
    assert_eq!(r.code(), "invalid_request");
    let r = push_packed(&w, &w.rita, packed(&["alpha"], &[&commit])).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::FORBIDDEN, "forbidden")
    );
    assert_eq!(commit_count(&w).await, 0);

    let files = BTreeMap::from([
        ("Source/a.txt", blob_id(b"alpha")),
        ("Content/x.umap", blob_id(b"map")),
    ]);
    let first = build(&files, None, "first", 1);
    let r = push_packed(&w, &w.bob, packed(&["alpha", "map"], &[&first])).await;
    assert_eq!(r.status, StatusCode::OK, "a new file needs no lock");
    let edited = BTreeMap::from([
        ("Source/a.txt", blob_id(b"alpha")),
        ("Content/x.umap", blob_id(b"map two")),
    ]);
    let edit = build(&edited, Some(first.id), "edit", 2);
    let r = push_packed(&w, &w.bob, packed(&["map two"], &[&edit])).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::CONFLICT, "lock_required")
    );
    assert_eq!(commit_count(&w).await, 1);

    let stale = build(
        &BTreeMap::from([("Source/a.txt", blob_id(b"beta"))]),
        None,
        "again",
        2,
    );
    let r = push_packed(&w, &w.bob, packed(&["beta"], &[&stale])).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.code());
    assert_eq!(commit_count(&w).await, 1);
}

#[tokio::test]
async fn a_frame_that_does_not_hash_to_its_id_is_push_invalid() {
    let w = world().await;
    let mut body = packed(&["alpha"], &[]);
    let mut raw = zstd::decode_all(&body[8..]).unwrap();
    let at = raw.len() - 2;
    raw[at] ^= 1;
    body.truncate(8);
    body.extend(zstd::encode_all(raw.as_slice(), 3).unwrap());
    let r = push_packed(&w, &w.bob, body).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::BAD_REQUEST, "push_invalid")
    );
}

#[tokio::test]
async fn a_packed_push_body_is_not_read_before_the_caller_is_authorized() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let w = world().await;
    for (token, want) in [
        ("pyn_unknown", StatusCode::UNAUTHORIZED),
        (w.rita.as_str(), StatusCode::FORBIDDEN),
    ] {
        let polled = Arc::new(AtomicBool::new(false));
        let req = Request::post("/v1/repos/alice/game/push/packed")
            .cred(&Cred::bearer(token))
            .body(watched_body(polled.clone()))
            .unwrap();
        let r = w.app.clone().oneshot(req).await.unwrap();
        assert_eq!(r.status(), want, "{token}");
        assert!(!polled.load(Ordering::SeqCst), "{token}: body read");
    }
}

#[tokio::test]
async fn a_packed_fetch_sends_trees_before_commits_and_the_blobs_a_client_lacks() {
    use pyn_pack::FrameKind;
    let w = world().await;
    let (first, second) = two_commits(&w).await;
    let big: Vec<u8> = vec![b'x'; pyn_chunk::SMALL_OBJECT + 1];
    let big_id = upload(&w, std::str::from_utf8(&big).unwrap()).await;
    let third = build(
        &BTreeMap::from([
            ("Source/a.txt", blob_id(b"gamma")),
            ("Docs/b.txt", blob_id(b"beta")),
            ("Docs/big.bin", big_id),
        ]),
        Some(second.id),
        "third",
        3,
    );
    assert_eq!(
        push(&w, &w.bob, push_body(&[&third])).await.status,
        StatusCode::OK
    );

    let (meta, all) = frames(&fetch_packed(&w, &w.rita, json!({"blobs_at": "main"})).await);
    assert_eq!(meta.refs.len(), 1);
    assert_eq!(meta.refs[0].head, Some(third.id.to_hex()));
    assert_eq!(meta.blobs_at, Some(third.id.to_hex()));
    assert_eq!(
        of_kind(&all, FrameKind::Commit),
        [first.id, second.id, third.id]
    );
    let first_commit = all
        .iter()
        .position(|f| f.kind == FrameKind::Commit)
        .unwrap();
    assert!(
        all[..first_commit]
            .iter()
            .all(|f| f.kind == FrameKind::Tree)
    );
    let mut blobs = of_kind(&all, FrameKind::Blob);
    blobs.sort_by_key(|b| b.to_hex());
    let mut want = vec![blob_id(b"gamma"), blob_id(b"beta")];
    want.sort_by_key(|b| b.to_hex());
    assert_eq!(blobs, want, "the large file is left for the object route");
    let last_commit = all
        .iter()
        .rposition(|f| f.kind == FrameKind::Commit)
        .unwrap();
    assert!(
        all[last_commit + 1..]
            .iter()
            .all(|f| f.kind == FrameKind::Blob)
    );

    let (_, all) = frames(
        &fetch_packed(
            &w,
            &w.rita,
            json!({"haves": [second.id.to_hex()], "blobs_at": third.id.to_hex(), "blobs_since": first.id.to_hex()}),
        )
        .await,
    );
    assert_eq!(of_kind(&all, FrameKind::Commit), [third.id]);
    assert_eq!(of_kind(&all, FrameKind::Blob), [blob_id(b"gamma")]);
    let (_, all) = frames(
        &fetch_packed(
            &w,
            &w.rita,
            json!({"haves": [third.id.to_hex()], "blobs_at": "main", "blobs_since": second.id.to_hex()}),
        )
        .await,
    );
    assert!(all.is_empty(), "{all:?}");

    let (_, all) = frames(&fetch_packed(&w, &w.rita, json!({"haves": [third.id.to_hex()]})).await);
    assert!(all.is_empty());
    let r = fetch_packed(&w, &w.rita, json!({"branches": ["nope"]})).await;
    assert_eq!(r.code(), "branch_not_found");
    let r = fetch_packed(&w, &w.rita, json!({"blobs_at": "nope"})).await;
    assert_eq!(r.code(), "commit_not_found");
}

#[tokio::test]
async fn a_pack_of_objects_stores_its_blobs_for_a_later_push() {
    let w = world().await;
    let uri = "/v1/repos/alice/game/objects/packed";
    let r = send_bytes(&w, &w.bob, uri, packed(&["alpha", "beta"], &[])).await;
    assert_eq!(
        r.status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let first = build(
        &BTreeMap::from([
            ("Source/a.txt", blob_id(b"alpha")),
            ("Docs/b.txt", blob_id(b"beta")),
        ]),
        None,
        "first",
        1,
    );
    let r = push(&w, &w.bob, push_body(&[&first])).await;
    assert_eq!(r.status, StatusCode::OK, "the blobs need no other upload");

    let second = build(
        &BTreeMap::from([("Source/a.txt", blob_id(b"gamma"))]),
        Some(first.id),
        "second",
        2,
    );
    let r = send_bytes(&w, &w.bob, uri, packed(&["gamma"], &[&second])).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_request")
    );
    let r = send_bytes(&w, &w.bob, uri, packed(&["delta", "delta", "delta"], &[])).await;
    assert_eq!(
        r.status,
        StatusCode::NO_CONTENT,
        "a repeated blob is stored once"
    );
    // One more than a 16 GiB object cut into the smallest chunks.
    let many = vec![blob_id(b"x"); (16usize << 30) / pyn_chunk::MIN_CHUNK + 2];
    let r = send_bytes(
        &w,
        &w.bob,
        uri,
        pack(|p| p.assemble(&blob_id(b"big"), &many).unwrap()),
    )
    .await;
    assert_eq!(r.code(), "invalid_request", "too many chunks");
    let r = send_bytes(&w, &w.rita, uri, packed(&["gamma"], &[])).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let whole = pack(|p| {
        p.object(pyn_pack::FrameKind::Blob, b"delta").unwrap();
    });
    let mut cut = whole.clone();
    cut.truncate(whole.len() - 1);
    let r = send_bytes(&w, &w.bob, uri, cut).await;
    assert_eq!(r.code(), "invalid_request", "a pack cut short is refused");
}

#[tokio::test]
async fn a_pack_refused_part_way_is_read_to_its_end_before_the_answer() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let w = world().await;
    let mut seed = 1u64;
    let mut noise = || -> Vec<u8> {
        (0..(900 << 10))
            .map(|_| {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (seed >> 56) as u8
            })
            .collect()
    };
    let blobs: Vec<Vec<u8>> = (0..8).map(|_| noise()).collect();
    let whole = pack(|p| {
        p.object(pyn_pack::FrameKind::Commit, b"not a commit")
            .unwrap();
        for body in &blobs {
            p.object(pyn_pack::FrameKind::Blob, body).unwrap();
        }
    });
    let total = whole.len();
    let read = Arc::new(AtomicUsize::new(0));
    let counted = read.clone();
    let pieces: Vec<Result<Vec<u8>, std::io::Error>> =
        whole.chunks(64 << 10).map(|c| Ok(c.to_vec())).collect();
    let body = Body::from_stream(futures_util::stream::iter(pieces).inspect(move |p| {
        if let Ok(p) = p {
            counted.fetch_add(p.len(), Ordering::SeqCst);
        }
    }));
    let req = Request::post("/v1/repos/alice/game/objects/packed")
        .cred(&Cred::bearer(&w.bob))
        .header("content-type", pyn_pack::CONTENT_TYPE)
        .body(body)
        .unwrap();
    let r = w.app.clone().oneshot(req).await.unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        read.load(Ordering::SeqCst),
        total,
        "the rest of the body is read before the answer"
    );
}

/// The file entries of the meta frames after the first.
fn listed(all: &[pyn_pack::Frame]) -> Vec<api::FileEntry> {
    all.iter()
        .filter(|f| f.kind == pyn_pack::FrameKind::Meta)
        .flat_map(|f| {
            serde_json::from_slice::<api::PackedFetchFiles>(&f.body)
                .unwrap()
                .files
        })
        .collect()
}

#[tokio::test]
async fn a_packed_fetch_lists_the_files_of_blobs_at_when_asked() {
    let w = world().await;
    let (first, second) = two_commits(&w).await;
    assert_eq!(
        lock(&w, &w.bob, "Content/x.umap", json!(null)).await,
        StatusCode::OK
    );
    let r = send(
        &w.app,
        "GET",
        "/v1/repos/alice/game/files",
        &w.rita,
        None,
        None,
    )
    .await;
    let page: api::FilePage = r.json();
    assert!(page.entries.iter().any(|e| e.lock.is_some()));

    let (meta, all) =
        frames(&fetch_packed(&w, &w.rita, json!({"blobs_at": "main", "files": true})).await);
    assert_eq!(meta.blobs_at, Some(second.id.to_hex()));
    assert!(meta.files);
    assert_eq!(listed(&all), page.entries);
    let pages: Vec<api::PackedFetchFiles> = all
        .iter()
        .filter(|f| f.kind == pyn_pack::FrameKind::Meta)
        .map(|f| serde_json::from_slice(&f.body).unwrap())
        .collect();
    assert_eq!(
        pages.iter().map(|p| p.more).collect::<Vec<_>>(),
        [false],
        "one page, the last"
    );
    let first_other = all.iter().position(|f| f.kind != pyn_pack::FrameKind::Meta);
    assert!(
        all[..first_other.unwrap()]
            .iter()
            .all(|f| f.kind == pyn_pack::FrameKind::Meta)
    );

    let (meta, all) = frames(
        &fetch_packed(
            &w,
            &w.rita,
            json!({"blobs_at": first.id.to_hex(), "files": true}),
        )
        .await,
    );
    let files = listed(&all);
    assert!(meta.files);
    assert_eq!(files.len(), 2);
    let a = files.iter().find(|e| e.path == "Source/a.txt").unwrap();
    assert_eq!(a.revision, None, "a shared file has no revision number");
    assert!(
        files.iter().all(|e| e.path != "Content/x.umap"),
        "a path the commit lacks is not listed for its lock"
    );

    let (meta, all) = frames(&fetch_packed(&w, &w.rita, json!({"blobs_at": "main"})).await);
    assert!(!meta.files);
    assert!(listed(&all).is_empty());
    let (meta, _) = frames(&fetch_packed(&w, &w.rita, json!({"files": true})).await);
    assert!(!meta.files, "files go with blobs_at");

    let (meta, _) = frames(
        &fetch_packed(
            &w,
            &w.rita,
            json!({"blobs_at": "refs/heads/main", "files": true}),
        )
        .await,
    );
    assert_eq!(meta.blobs_at, Some(second.id.to_hex()));
    let r = fetch_packed(
        &w,
        &w.rita,
        json!({"blobs_at": format!("refs/heads/{}", second.id.to_hex())}),
    )
    .await;
    assert_eq!(
        r.code(),
        "branch_not_found",
        "refs/heads/ never names a commit"
    );
}

#[tokio::test]
async fn a_packed_push_asked_for_paths_answers_each_changed_path_once() {
    let w = world().await;
    let first = build(
        &BTreeMap::from([
            ("Source/a.txt", blob_id(b"alpha")),
            ("Docs/b.txt", blob_id(b"beta")),
        ]),
        None,
        "first",
        1,
    );
    let second = build(
        &BTreeMap::from([("Source/a.txt", blob_id(b"gamma"))]),
        Some(first.id),
        "second",
        2,
    );
    let r = send_bytes(
        &w,
        &w.bob,
        "/v1/repos/alice/game/push/packed?revisions=paths",
        packed(&["alpha", "beta", "gamma"], &[&first, &second]),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let done: api::PushResponse = r.json();
    assert_eq!(done.head, second.id.to_hex());
    assert!(done.revisions.is_empty());
    assert_eq!(
        done.counts,
        Some(api::PushCounts {
            commits: 2,
            revisions: 4
        })
    );
    let paths: Vec<_> = done
        .paths
        .iter()
        .map(|p| (p.path.as_str(), p.revision, p.deleted))
        .collect();
    assert_eq!(
        paths,
        [("Docs/b.txt", None, true), ("Source/a.txt", None, false)]
    );
    let body: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
    assert!(body["revisions"].as_array().unwrap().is_empty());

    let r = send_bytes(
        &w,
        &w.bob,
        "/v1/repos/alice/game/push/packed?revisions=some",
        packed(&[], &[]),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_packed_fetch_follows_the_repositorys_read_access() {
    let w = world().await;
    two_commits(&w).await;
    let req = Request::post("/v1/repos/alice/game/fetch/packed")
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let r = w.app.clone().oneshot(req).await.unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let eve = sign_up(&w.app, "eve").await;
    assert_eq!(
        fetch_packed(&w, &eve, json!({})).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_stalled_push_upload_holds_no_slot_that_reads_or_other_pushes_use() {
    let w = world_on(app_with(RequestLimits {
        request_timeout: Some(std::time::Duration::from_millis(400)),
        body_idle_timeout: Some(std::time::Duration::from_secs(30)),
        max_expensive: 1,
        ..RequestLimits::default()
    }))
    .await;
    let mut stalled = Vec::new();
    for (token, repo) in [
        (w.bob.as_str(), "alice/game"),
        ("pyn_unknown", "alice/game"),
    ] {
        for route in ["push", "push/packed"] {
            let req = Request::post(format!("/v1/repos/{repo}/{route}"))
                .cred(&Cred::bearer(token))
                .header("content-type", "application/json")
                .body(Body::from_stream(futures_util::stream::pending::<
                    Result<axum::body::Bytes, std::io::Error>,
                >()))
                .unwrap();
            let app = w.app.clone();
            stalled.push(tokio::spawn(async move { app.oneshot(req).await }));
        }
    }
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    let read = send(
        &w.app,
        "GET",
        "/v1/repos/alice/game/summary",
        &w.alice,
        None,
        None,
    )
    .await;
    assert_eq!(read.status, StatusCode::OK);

    let blob = upload(&w, "x").await;
    let c1 = build(&BTreeMap::from([("a.txt", blob)]), None, "one", 1);
    let r = push(&w, &w.bob, push_body(&[&c1])).await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    assert_eq!(commit_count(&w).await, 1);
    for task in stalled {
        task.abort();
    }
}

const FILES: &str = "/v1/repos/alice/game";

/// A root, a side line editing the exclusive map twice, a local line editing it too, and the merge that settles it.
async fn import_history(w: &World) -> Vec<Built> {
    let (a, x0) = (upload(w, "1\n2\n").await, upload(w, "x0").await);
    let base = BTreeMap::from([("Source/a.txt", a), ("Content/x.umap", x0)]);
    let root = build(&base, None, "root", 1);
    let mut side = base.clone();
    side.insert("Content/x.umap", upload(w, "x1").await);
    let one = build(&side, Some(root.id), "side one", 2);
    side.insert("Content/x.umap", upload(w, "x2").await);
    let two = build(&side, Some(one.id), "side two", 3);
    let mut ours = base.clone();
    ours.insert("Source/b.txt", upload(w, "b").await);
    ours.insert("Content/x.umap", upload(w, "x3").await);
    let local = build(&ours, Some(root.id), "local", 4);
    ours.insert("Content/x.umap", upload(w, "x4").await);
    let merge = build_with(&ours, vec![local.id, two.id], "merge", 5);
    vec![root, one, two, local, merge]
}

fn all(parts: &[Built]) -> Vec<&Built> {
    parts.iter().collect()
}

async fn nothing_landed(w: &World) {
    assert_eq!(commit_count(w).await, 0);
    let r = send(
        &w.app,
        "GET",
        &format!("{FILES}/branches"),
        &w.alice,
        None,
        None,
    )
    .await;
    assert!(
        r.status.is_success(),
        "{}",
        String::from_utf8_lossy(&r.body)
    );
}

#[tokio::test]
async fn the_capabilities_advertise_the_first_push_import() {
    let w = world().await;
    let req = Request::get("/v1/capabilities")
        .body(Body::empty())
        .unwrap();
    let r = w.app.clone().oneshot(req).await.unwrap();
    let bytes = r.into_body().collect().await.unwrap().to_bytes();
    let caps: api::ServerCapabilities = serde_json::from_slice(&bytes).unwrap();
    assert!(caps.push_import);
}

#[tokio::test]
async fn a_first_push_with_merges_and_exclusive_edits_lands_whole_without_locks() {
    let w = world().await;
    let parts = import_history(&w).await;
    let r = push(&w, &w.bob, push_body(&all(&parts))).await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let done: api::PushResponse = r.json();
    assert_eq!(done.head, parts[4].id.to_hex());
    assert_eq!(commit_count(&w).await, 5);
    for part in &parts {
        let r = send(
            &w.app,
            "GET",
            &format!("{FILES}/commits/{}", part.id.to_hex()),
            &w.alice,
            None,
            None,
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "ids are kept");
    }
    let r = send(
        &w.app,
        "GET",
        &format!("{FILES}/history?path=Content/x.umap"),
        &w.alice,
        None,
        None,
    )
    .await;
    let ids: Vec<u64> = r
        .json::<api::HistoryPage>()
        .revisions
        .iter()
        .map(|r| r.id.unwrap())
        .collect();
    assert_eq!(ids, [5, 4, 3, 2, 1], "one revision per edit, newest first");

    let r = send(
        &w.app,
        "GET",
        &format!("{FILES}/audit"),
        &w.alice,
        None,
        None,
    )
    .await;
    let entries = r.json::<api::AuditPage>().entries;
    let count = |action: &str| entries.iter().filter(|e| e.action == action).count();
    assert_eq!(
        count("checkin"),
        7,
        "a revision for each edit, side ones too"
    );
    assert_eq!(count("branch_merged"), 1);
    assert!(
        entries
            .iter()
            .filter(|e| e.action == "checkin")
            .all(|e| e.actor == "bob")
    );

    // The next push is an ordinary one: the exclusive map needs a lock again.
    let mut files: BTreeMap<&str, ObjectId> = BTreeMap::new();
    files.insert("Content/x.umap", upload(&w, "x5").await);
    let next = build(&files, Some(parts[4].id), "next", 6);
    let r = push(&w, &w.bob, push_body(&[&next])).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::CONFLICT, "lock_required")
    );
}

#[tokio::test]
async fn a_first_push_keeps_every_other_check_and_a_refusal_leaves_the_repository_empty() {
    let w = world().await;
    let parts = import_history(&w).await;
    let body = || push_body(&all(&parts));

    let r = push(&w, &w.rita, body()).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::FORBIDDEN, "forbidden")
    );
    let r = send(
        &w.app,
        "POST",
        "/v1/tokens",
        &w.alice,
        None,
        Some(json!({
            "name": "reader", "agent": true,
            "repository_access": {"mode": "selected", "repos": ["alice/game"]},
            "permissions": [{"resource": "contents", "level": "read"}],
        })),
    )
    .await;
    let agent = r.json::<serde_json::Value>()["token"]
        .as_str()
        .unwrap()
        .to_string();
    let r = push(&w, &agent, body()).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::FORBIDDEN, "forbidden")
    );

    let blob = upload(&w, "x").await;
    let bad_path = build(
        &BTreeMap::from([(".pyn/local_only/config.toml", blob)]),
        None,
        "path",
        1,
    );
    let r = push(&w, &w.bob, push_body(&[&bad_path])).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_path")
    );
    let never = blob_id(b"never uploaded");
    let missing = build(
        &BTreeMap::from([("Source/m.txt", never)]),
        None,
        "missing",
        1,
    );
    let r = push(&w, &w.bob, push_body(&[&missing])).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::BAD_REQUEST, "object_missing")
    );
    let mut lie = body();
    lie["commits"][0]["id"] = json!(parts[1].id.to_hex());
    let r = push(&w, &w.bob, lie).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::BAD_REQUEST, "push_invalid")
    );

    let bad = upload(&w, "this is not [valid toml").await;
    let mut side = BTreeMap::from([("Source/a.txt", blob)]);
    let root = build(&side, None, "root", 1);
    side.insert(".pyn/pyn.toml", bad);
    let junk = build(&side, Some(root.id), "side policy", 2);
    let merge = build_with(&side, vec![root.id, junk.id], "merge policy", 3);
    let r = push(&w, &w.alice, push_body(&[&root, &junk, &merge])).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_rules")
    );
    let good = upload(&w, A_EXCLUSIVE).await;
    side.insert(".pyn/pyn.toml", good);
    let policy = build(&side, Some(root.id), "side policy", 2);
    let merge = build_with(&side, vec![root.id, policy.id], "merge policy", 3);
    let r = push(&w, &w.bob, push_body(&[&root, &policy, &merge])).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::FORBIDDEN, "forbidden"),
        "a writer cannot bring a policy"
    );
    nothing_landed(&w).await;

    let entries: Vec<_> = (0..=100_000)
        .map(|i| pyn_object::TreeEntry {
            mode: FileMode::Regular,
            name: format!("f{i}").into_bytes(),
            id: blob,
        })
        .collect();
    let tree = pyn_object::encode_tree(Algorithm::Sha256, &entries).unwrap();
    let tree_id = hash_object(Algorithm::Sha256, Kind::Tree, &tree).unwrap();
    let raw = pyn_object::Commit {
        tree: tree_id,
        parents: vec![],
        author: signed("carol", T0),
        committer: signed("carol", T0),
        extra_headers: vec![],
        message: b"wide\n".to_vec(),
    }
    .encode(Algorithm::Sha256)
    .unwrap();
    let id = hash_object(Algorithm::Sha256, Kind::Commit, &raw).unwrap();
    let wide = Built {
        id,
        raw,
        trees: vec![(tree_id, tree)],
    };
    let r = push(&w, &w.bob, push_body(&[&wide])).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::BAD_REQUEST, "push_invalid")
    );
    nothing_landed(&w).await;

    // The repository is still empty, so the same history is accepted as an import afterwards.
    let r = push(&w, &w.bob, body()).await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
}

#[tokio::test]
async fn someone_elses_lock_stops_a_first_push_and_stays() {
    let w = world().await;
    let parts = import_history(&w).await;
    assert_eq!(
        checkout(&w, &w.alice, "Content/x.umap", json!(null)).await,
        StatusCode::OK
    );
    let r = push(&w, &w.bob, push_body(&all(&parts))).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::CONFLICT, "lock_held")
    );
    nothing_landed(&w).await;
    let r = send(
        &w.app,
        "GET",
        &format!("{FILES}/locks"),
        &w.alice,
        None,
        None,
    )
    .await;
    assert!(String::from_utf8_lossy(&r.body).contains("Content/x.umap"));

    let r = push(&w, &w.alice, push_body(&all(&parts))).await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let r = send(
        &w.app,
        "GET",
        &format!("{FILES}/locks"),
        &w.alice,
        None,
        None,
    )
    .await;
    assert!(
        !String::from_utf8_lossy(&r.body).contains("Content/x.umap"),
        "the importer's own lock is used up"
    );
}

#[tokio::test]
async fn a_first_push_past_the_repository_storage_cap_is_refused_whole() {
    let w = world().await;
    let parts = import_history(&w).await;
    let r = send(
        &w.app,
        "PUT",
        &format!("{FILES}/storage-cap"),
        &w.alice,
        None,
        Some(json!({"storage_bytes": 8})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let r = push(&w, &w.bob, push_body(&all(&parts))).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::CONFLICT, "repo_storage_limit_reached")
    );
    nothing_landed(&w).await;
}

#[tokio::test]
async fn a_first_push_is_held_to_the_upload_limit() {
    let w = world_on(app_built(Default::default(), Some((1, 64)))).await;
    let parts = import_history(&w).await;
    let req = Request::post(format!("{FILES}/push"))
        .cred(&Cred::bearer(&w.bob))
        .header("content-type", "application/json")
        .body(Body::from_stream(futures_util::stream::pending::<
            Result<axum::body::Bytes, std::io::Error>,
        >()))
        .unwrap();
    let app = w.app.clone();
    let stalled = tokio::spawn(async move { app.oneshot(req).await });
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let r = push(&w, &w.bob, push_body(&all(&parts))).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::TOO_MANY_REQUESTS, "uploads_busy")
    );
    stalled.abort();
    nothing_landed(&w).await;
}

#[tokio::test]
async fn two_first_pushes_at_once_leave_one_import() {
    let w = world().await;
    let mut tasks = Vec::new();
    for i in 0..4 {
        let blob = upload(&w, &format!("v{i}")).await;
        let more = upload(&w, &format!("w{i}")).await;
        let root = build(
            &BTreeMap::from([("Content/x.umap", blob)]),
            None,
            &format!("root {i}"),
            i,
        );
        let child = build(
            &BTreeMap::from([("Content/x.umap", more)]),
            Some(root.id),
            &format!("child {i}"),
            10 + i,
        );
        let (app, token, body) = (w.app.clone(), w.bob.clone(), push_body(&[&root, &child]));
        tasks.push(tokio::spawn(async move {
            send(
                &app,
                "POST",
                "/v1/repos/alice/game/push",
                &token,
                None,
                Some(body),
            )
            .await
        }));
    }
    let mut won = 0;
    for task in tasks {
        let r = task.await.unwrap();
        match r.status {
            StatusCode::OK => won += 1,
            _ => assert_eq!(
                (r.status, r.code().as_str()),
                (StatusCode::CONFLICT, "not_fast_forward")
            ),
        }
    }
    assert_eq!(won, 1);
    assert_eq!(commit_count(&w).await, 2);
}

#[tokio::test]
async fn a_first_push_comes_through_the_packed_route_with_its_content_sent_ahead() {
    let w = world().await;
    let parts = import_history(&w).await;
    // Content stored ahead is referenced by nothing until the push lands.
    let ahead = pack(|p| {
        p.object(pyn_pack::FrameKind::Blob, b"sent ahead").unwrap();
    });
    let r = send_bytes(&w, &w.bob, &format!("{FILES}/objects/packed"), ahead).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    nothing_landed(&w).await;
    let body = packed(&[], &all(&parts));
    let r = push_packed(&w, &w.bob, body).await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    assert_eq!(r.json::<api::PushResponse>().head, parts[4].id.to_hex());
    assert_eq!(commit_count(&w).await, 5);
}

#[tokio::test]
async fn the_answer_to_a_first_push_lists_no_revision_and_each_paths_newest_with_paths() {
    for route in ["push", "push/packed", "push/packed?revisions=paths"] {
        let w = world().await;
        let parts = import_history(&w).await;
        let r = match route {
            "push" => push(&w, &w.bob, push_body(&all(&parts))).await,
            _ => {
                let body = packed(&[], &all(&parts));
                send_bytes(&w, &w.bob, &format!("{FILES}/{route}"), body).await
            }
        };
        assert_eq!(r.status, StatusCode::OK, "{route}");
        let done: api::PushResponse = r.json();
        assert_eq!(done.head, parts[4].id.to_hex());
        let newest = [
            ("Content/x.umap", Some(5)),
            ("Source/a.txt", None),
            ("Source/b.txt", None),
        ];
        if route.ends_with("paths") {
            assert!(done.revisions.is_empty());
            let paths = done.paths.iter().map(|p| (p.path.as_str(), p.revision));
            assert_eq!(paths.collect::<Vec<_>>(), newest);
            let counts = done.counts.unwrap();
            assert_eq!((counts.commits, counts.revisions), (5, 5), "{counts:?}");
        } else {
            // No revision is listed; the client reads the branch.
            assert!(done.revisions.is_empty() && done.paths.is_empty() && done.counts.is_none());
        }
    }
}

const MAP: &str = "Content/x.umap";

/// A world whose pushes say what they edited from, over the JSON or the packed route.
struct Claiming {
    w: World,
    packed: bool,
}

impl Claiming {
    async fn new(packed: bool) -> Self {
        Self {
            w: world().await,
            packed,
        }
    }

    async fn push(&self, branch: &str, part: &Built, claims: &[(&str, Option<ObjectId>)]) -> Reply {
        let claims: BTreeMap<String, Option<String>> = claims
            .iter()
            .map(|(p, id)| (p.to_string(), id.map(|id| id.to_hex())))
            .collect();
        if !self.packed {
            let mut body = branch_body(branch, push_body(&[part]));
            body["edited_from"] = json!(claims);
            return push(&self.w, &self.w.bob, body).await;
        }
        let meta = serde_json::to_vec(&api::PackedPushMeta {
            edited_from: claims,
        })
        .unwrap();
        let body = pack(|w| {
            use pyn_pack::FrameKind;
            w.object(FrameKind::Meta, &meta).unwrap();
            for (_, tree) in &part.trees {
                w.object(FrameKind::Tree, tree).unwrap();
            }
            w.object(FrameKind::Commit, &part.raw).unwrap();
        });
        let uri = format!("/v1/repos/alice/game/push/packed?branch={branch}");
        send_bytes(&self.w, &self.w.bob, &uri, body).await
    }

    async fn lands(&self, branch: &str, part: &Built, claims: &[(&str, Option<ObjectId>)]) {
        let r = self.push(branch, part, claims).await;
        assert_eq!(
            r.status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&r.body)
        );
    }

    async fn refused(&self, branch: &str, part: &Built, claims: &[(&str, Option<ObjectId>)]) {
        let before = self.state().await;
        let r = self.push(branch, part, claims).await;
        assert_eq!(
            (r.status, r.code().as_str()),
            (StatusCode::CONFLICT, "stale_base"),
            "{claims:?}: {}",
            String::from_utf8_lossy(&r.body)
        );
        assert_eq!(self.state().await, before, "a refusal writes nothing");
    }

    /// The branches with their heads, and the map's history.
    async fn state(&self) -> (String, String) {
        let get = |uri: &'static str| async move {
            let r = send(&self.w.app, "GET", uri, &self.w.alice, None, None).await;
            String::from_utf8(r.body).unwrap()
        };
        (
            get("/v1/repos/alice/game/branches").await,
            get("/v1/repos/alice/game/history?path=Content/x.umap").await,
        )
    }

    async fn lock(&self, path: &str, revision: u64) {
        let status = lock(&self.w, &self.w.bob, path, json!(revision)).await;
        assert_eq!(status, StatusCode::OK, "lock at r{revision}");
    }
}

fn mapped(x: ObjectId, parent: ObjectId, n: i64) -> Built {
    build(&BTreeMap::from([(MAP, x)]), Some(parent), "map", n)
}

#[tokio::test]
async fn a_push_is_held_to_what_it_says_it_edited() {
    for packed in [false, true] {
        let c = Claiming::new(packed).await;
        let (one, two) = (upload(&c.w, "one").await, upload(&c.w, "two").await);
        let (three, four) = (upload(&c.w, "three").await, upload(&c.w, "four").await);
        let side = upload(&c.w, "side").await;
        let unknown = blob_id(b"a map the server lost");

        let base = build(&BTreeMap::from([(MAP, one)]), None, "add", 1);
        c.lands("main", &base, &[(MAP, None)]).await;
        c.lock(MAP, 1).await;
        let second = mapped(two, base.id, 2);
        c.lands("main", &second, &[(MAP, Some(one))]).await;

        c.lock(MAP, 2).await;
        let third = mapped(three, second.id, 3);
        for claim in [Some(one), None, Some(unknown)] {
            c.refused("main", &third, &[(MAP, claim)]).await;
        }
        c.lands("main", &third, &[(MAP, Some(two))]).await;

        // A version made on another branch after the one being replaced.
        c.lock(MAP, 3).await;
        let aside = mapped(side, third.id, 4);
        c.lands("side", &aside, &[(MAP, Some(three))]).await;
        c.lock(MAP, 3).await;
        let fourth = mapped(four, third.id, 5);
        c.lands("main", &fourth, &[(MAP, Some(side))]).await;

        // A new branch is judged from its start, here behind `main`.
        c.lock(MAP, 5).await;
        let early = mapped(upload(&c.w, "early").await, base.id, 6);
        c.refused("early", &early, &[(MAP, Some(unknown))]).await;
        c.lands("early", &early, &[(MAP, Some(three))]).await;

        // A claim older than what is replaced, or from a line that does not hold it, is refused.
        c.lock(MAP, 5).await;
        let fifth = mapped(one, fourth.id, 7);
        c.refused("main", &fifth, &[(MAP, Some(three))]).await;
        c.refused("main", &fifth, &[(MAP, Some(side))]).await;
        c.lands("main", &fifth, &[]).await;
    }
}

#[tokio::test]
async fn deletions_and_new_files_are_held_to_their_claims() {
    for packed in [false, true] {
        let c = Claiming::new(packed).await;
        let (one, two) = (upload(&c.w, "one").await, upload(&c.w, "two").await);
        let keep = upload(&c.w, "keep").await;
        let files = |x: Option<ObjectId>| {
            let mut files = BTreeMap::from([("Source/a.txt", keep)]);
            files.extend(x.map(|x| (MAP, x)));
            files
        };
        let base = build(&files(Some(one)), None, "add", 1);
        c.lands("main", &base, &[]).await;

        c.lock(MAP, 1).await;
        let gone = build(&files(None), Some(base.id), "remove", 2);
        c.refused("main", &gone, &[(MAP, Some(two))]).await;
        c.refused("main", &gone, &[(MAP, None)]).await;
        c.lands("main", &gone, &[(MAP, Some(one))]).await;

        c.lock(MAP, 2).await;
        let back = build(&files(Some(two)), Some(gone.id), "add again", 3);
        c.refused("main", &back, &[(MAP, Some(one))]).await;
        c.lands("main", &back, &[(MAP, None)]).await;

        // Claims for a shared path, or one the push leaves as it was, say nothing.
        let mut new = files(Some(two));
        new.insert("Content/y.umap", one);
        new.insert("Source/a.txt", one);
        let new = build(&new, Some(back.id), "new", 4);
        c.refused("main", &new, &[("Content/y.umap", Some(keep))])
            .await;
        let claims = [
            ("Content/y.umap", None),
            ("Source/a.txt", Some(two)),
            (MAP, Some(one)),
        ];
        c.lands("main", &new, &claims).await;
    }
}

#[tokio::test]
async fn a_merge_and_its_side_commit_are_held_to_the_claim() {
    for packed in [false, true] {
        let c = Claiming::new(packed).await;
        let (one, two) = (upload(&c.w, "one").await, upload(&c.w, "two").await);
        let (theirs, settled) = (upload(&c.w, "theirs").await, upload(&c.w, "settled").await);
        let base = build(&BTreeMap::from([(MAP, one)]), None, "add", 1);
        c.lands("main", &base, &[]).await;
        c.lock(MAP, 1).await;
        let aside = mapped(theirs, base.id, 2);
        c.lands("side", &aside, &[(MAP, Some(one))]).await;
        c.lock(MAP, 1).await;
        let ours = mapped(two, base.id, 3);
        c.lands("main", &ours, &[(MAP, Some(one))]).await;

        c.lock(MAP, 3).await;
        let merge = build_with(
            &BTreeMap::from([(MAP, settled)]),
            vec![ours.id, aside.id],
            "merge",
            4,
        );
        c.refused("main", &merge, &[(MAP, Some(one))]).await;
        c.refused("main", &merge, &[(MAP, Some(theirs))]).await;
        c.lands("main", &merge, &[(MAP, Some(two))]).await;
    }
}

#[tokio::test]
async fn a_packed_push_claims_a_path_once() {
    let w = world().await;
    let meta = serde_json::to_vec(&api::PackedPushMeta {
        edited_from: BTreeMap::from([(MAP.to_string(), None)]),
    })
    .unwrap();
    let body = pack(|p| {
        p.object(pyn_pack::FrameKind::Meta, &meta).unwrap();
        p.object(pyn_pack::FrameKind::Meta, &meta).unwrap();
    });
    let r = push_packed(&w, &w.bob, body).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_request")
    );
}
