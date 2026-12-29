//! The enforcement point over HTTP (pyn#1784): every route that moves a branch is one of core's write paths, whose
//! rule matrix is `pyn_core::contract::enforcement`, and the routes answer its refusals with their codes.

use crate::cred;
use cred::{Cred, WithCred};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use http_body_util::BodyExt;
use pyn_core::commit_record::{TreeChange, tree_of};
use pyn_core::memory::{
    MemoryAccessStore, MemoryAuditStore, MemoryMetadataStore, MemoryObjectStore,
};
use pyn_core::{
    AccessConfig, AccessService, AuthProvider, FileMode, ObjectId, RegistrationMode, RepoPath,
    Repositories, Rules, SystemClock, WritePath,
};
use pyn_object::{Algorithm, Kind, Signature, hash_object};
use pyn_proto as api;
use pyn_server::auth::{BearerAuth, DevHeaderAuth};
use pyn_server::{AppState, declarations, router};
use serde_json::{Value, json};
use tower::ServiceExt;

const PASSWORD: &str = "correct horse battery";
const RULES: &str = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\"]\n";
const REPO: &str = "/v1/repos/{owner}/{name}";

/// Every write route of a repository: the write path it moves a branch by, or why it moves none.
const ROUTES: &[(&str, &str, Result<WritePath, &str>)] = &[
    ("POST", "/checkin", Ok(WritePath::Checkin)),
    ("POST", "/changesets", Ok(WritePath::Changeset)),
    ("POST", "/restore", Ok(WritePath::Restore)),
    ("POST", "/push", Ok(WritePath::Push)),
    ("POST", "/push/packed", Ok(WritePath::Push)),
    ("POST", "/merge", Ok(WritePath::Merge)),
    ("POST", "/pulls/{number}/merge", Ok(WritePath::PullMerge)),
    ("PUT", "/storage-cap", Err("repository setting")),
    ("PATCH", "", Err("repository settings")),
    ("DELETE", "", Err("removes the whole repository")),
    ("PUT", "/icon", Err("repository setting")),
    ("DELETE", "/icon", Err("repository setting")),
    (
        "POST",
        "/forks",
        Err("a new repository from an existing head"),
    ),
    ("PUT", "/star", Err("account state")),
    ("DELETE", "/star", Err("account state")),
    ("PUT", "/watch", Err("account state")),
    ("DELETE", "/watch", Err("account state")),
    ("POST", "/users", Err("access")),
    ("POST", "/invites", Err("access")),
    ("DELETE", "/invites/{id}", Err("access")),
    ("PUT", "/roles/{role}", Err("access")),
    ("PUT", "/members/{user}", Err("access")),
    ("DELETE", "/members/{user}", Err("access")),
    ("PUT", "/teams/{team}", Err("access")),
    ("DELETE", "/teams/{team}", Err("access")),
    ("PUT", "/base-role", Err("access")),
    ("POST", "/webhooks", Err("access")),
    ("PATCH", "/webhooks/{id}", Err("access")),
    ("DELETE", "/webhooks/{id}", Err("access")),
    ("POST", "/webhooks/{id}/secrets", Err("access")),
    (
        "DELETE",
        "/webhooks/{id}/secrets/{secret_id}",
        Err("access"),
    ),
    (
        "POST",
        "/webhooks/{id}/deliveries/{delivery_id}/redeliver",
        Err("access"),
    ),
    ("POST", "/webhooks/{id}/ping", Err("access")),
    ("POST", "/info/lfs/locks", Err("a lock")),
    ("POST", "/info/lfs/locks/verify", Err("a read")),
    ("POST", "/info/lfs/locks/{id}/unlock", Err("a lock")),
    ("POST", "/info/lfs/objects/batch", Err("objects, not refs")),
    ("POST", "/info/lfs/objects/verify", Err("objects, not refs")),
    ("PUT", "/info/lfs/objects/{oid}", Err("objects, not refs")),
    (
        "POST",
        "/info/lfs/objects/{oid}/tus",
        Err("objects, not refs"),
    ),
    (
        "PATCH",
        "/info/lfs/objects/{oid}/tus",
        Err("objects, not refs"),
    ),
    (
        "DELETE",
        "/info/lfs/objects/{oid}/tus",
        Err("objects, not refs"),
    ),
    ("POST", "/checkout", Err("a lock")),
    ("POST", "/release", Err("a lock")),
    ("POST", "/renew", Err("a lock")),
    ("POST", "/force-unlock", Err("a lock")),
    ("POST", "/policy/preview", Err("a read")),
    ("PUT", "/objects", Err("objects, not refs")),
    ("PUT", "/objects/chunk", Err("objects, not refs")),
    ("POST", "/objects/missing", Err("a read")),
    ("POST", "/objects/assemble", Err("objects, not refs")),
    ("POST", "/objects/packed", Err("objects, not refs")),
    ("POST", "/pulls", Err("a proposal; its merge is the write")),
    ("PATCH", "/pulls/{number}", Err("pull request text")),
    ("POST", "/pulls/{number}/comments", Err("pull request text")),
    ("POST", "/pulls/{number}/close", Err("pull request state")),
    ("POST", "/pulls/{number}/reopen", Err("pull request state")),
    ("POST", "/pulls/{number}/reviews", Err("a review")),
    (
        "POST",
        "/pulls/{number}/reviews/{review}/dismiss",
        Err("a review"),
    ),
    ("POST", "/pulls/{number}/threads", Err("a review")),
    (
        "POST",
        "/pulls/{number}/threads/{thread}/replies",
        Err("a review"),
    ),
    (
        "POST",
        "/pulls/{number}/threads/{thread}/resolve",
        Err("a review"),
    ),
    (
        "POST",
        "/pulls/{number}/threads/{thread}/unresolve",
        Err("a review"),
    ),
    ("POST", "/pulls/{number}/reviewers", Err("a review")),
    (
        "DELETE",
        "/pulls/{number}/reviewers/{reviewer}",
        Err("a review"),
    ),
    ("PUT", "/review-rule", Err("repository setting")),
    (
        "POST",
        "/branches",
        Err("a new branch at an existing commit; no path moves"),
    ),
    (
        "DELETE",
        "/branches/{*branch}",
        Err("removes a name; never the default branch"),
    ),
    (
        "PATCH",
        "/branches/{*branch}",
        Err("renames a branch; never the default branch"),
    ),
    ("POST", "/tags", Err("makes or moves a tag, never a branch")),
    ("DELETE", "/tags/{*tag}", Err("removes a tag's name")),
    ("POST", "/issues", Err("issues, no repository content")),
    (
        "PATCH",
        "/issues/{number}",
        Err("issues, no repository content"),
    ),
    (
        "POST",
        "/issues/{number}/close",
        Err("issues, no repository content"),
    ),
    (
        "POST",
        "/issues/{number}/reopen",
        Err("issues, no repository content"),
    ),
    (
        "POST",
        "/issues/{number}/comments",
        Err("issues, no repository content"),
    ),
    (
        "PATCH",
        "/issues/{number}/comments/{id}",
        Err("issues, no repository content"),
    ),
    (
        "DELETE",
        "/issues/{number}/comments/{id}",
        Err("issues, no repository content"),
    ),
    (
        "PUT",
        "/issues/{number}/labels/{label}",
        Err("issues, no repository content"),
    ),
    (
        "DELETE",
        "/issues/{number}/labels/{label}",
        Err("issues, no repository content"),
    ),
    (
        "PUT",
        "/issues/{number}/assignees/{user}",
        Err("issues, no repository content"),
    ),
    (
        "DELETE",
        "/issues/{number}/assignees/{user}",
        Err("issues, no repository content"),
    ),
    ("POST", "/labels", Err("issues, no repository content")),
    (
        "PATCH",
        "/labels/{label}",
        Err("issues, no repository content"),
    ),
    (
        "DELETE",
        "/labels/{label}",
        Err("issues, no repository content"),
    ),
    ("POST", "/milestones", Err("issues, no repository content")),
    (
        "PATCH",
        "/milestones/{milestone}",
        Err("issues, no repository content"),
    ),
    (
        "DELETE",
        "/milestones/{milestone}",
        Err("issues, no repository content"),
    ),
    (
        "PUT",
        "/issues/{number}/milestone/{milestone}",
        Err("issues, no repository content"),
    ),
    (
        "DELETE",
        "/issues/{number}/milestone",
        Err("issues, no repository content"),
    ),
    (
        "PUT",
        "/issue-settings",
        Err("issues, no repository content"),
    ),
    ("POST", "/fetch", Err("a read")),
    ("POST", "/fetch/packed", Err("a read")),
    ("POST", "/merge/preview", Err("a read")),
];

#[test]
fn every_repository_write_route_is_a_write_path_or_moves_no_branch() {
    let table: BTreeMap<(String, String), Result<WritePath, &str>> = ROUTES
        .iter()
        .map(|(m, p, w)| ((m.to_string(), format!("{REPO}{p}")), *w))
        .collect();
    assert_eq!(table.len(), ROUTES.len(), "a route is listed twice");
    let routes: BTreeSet<(String, String)> = declarations()
        .into_iter()
        .filter(|d| {
            [Method::POST, Method::PUT, Method::PATCH, Method::DELETE].contains(&d.method)
                && d.path.starts_with(REPO)
        })
        .map(|d| (d.method.to_string(), d.path.to_string()))
        .collect();
    let unlisted: Vec<_> = routes.iter().filter(|r| !table.contains_key(*r)).collect();
    assert!(
        unlisted.is_empty(),
        "a repository write route is neither a write path nor listed as moving no branch: {unlisted:?}"
    );
    let stale: Vec<_> = table.keys().filter(|r| !routes.contains(*r)).collect();
    assert!(stale.is_empty(), "no such route: {stale:?}");
    let reached: BTreeSet<WritePath> = table.values().filter_map(|w| w.ok()).collect();
    for path in WritePath::ALL {
        assert!(
            path == WritePath::Conversion || reached.contains(&path),
            "no route reaches {path:?}"
        );
    }
}

fn app() -> Router {
    app_on(Arc::new(MemoryMetadataStore::new()))
}

fn app_on(meta: Arc<MemoryMetadataStore>) -> Router {
    let clock = Arc::new(SystemClock);
    let objects = Arc::new(pyn_core::ChunkedBackend::new(Arc::new(
        MemoryObjectStore::new(),
    )));
    let audit = Arc::new(MemoryAuditStore::new());
    let access = Arc::new(
        AccessService::new(
            Arc::new(MemoryAccessStore::new()),
            clock.clone(),
            Arc::new(pyn_core::MemoryLimitEvents::new()),
        )
        .with_config(AccessConfig {
            registration: RegistrationMode::Open,
            require_email_verification: false,
            ..AccessConfig::default()
        })
        .with_registry(meta.clone())
        .with_audit(audit.clone()),
    );
    let repos = Arc::new(Repositories::new(
        meta,
        objects.clone(),
        audit,
        access.clone(),
        clock,
        Rules::from_toml(RULES).unwrap(),
    ));
    router(AppState {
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
    })
}

struct Reply {
    status: StatusCode,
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

    fn refused(&self, status: StatusCode, code: &str, what: &str) {
        assert_eq!(
            (self.status, self.code().as_str()),
            (status, code),
            "{what}: {}",
            String::from_utf8_lossy(&self.body)
        );
    }

    fn ok(&self, what: &str) {
        assert!(
            self.status.is_success(),
            "{what}: {} {}",
            self.status,
            String::from_utf8_lossy(&self.body)
        );
    }
}

async fn send(app: &Router, method: &str, uri: &str, token: &str, body: Option<Value>) -> Reply {
    let b = Request::builder()
        .method(method)
        .uri(uri)
        .cred(&Cred::bearer(token));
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
        body: body.collect().await.unwrap().to_bytes().to_vec(),
    }
}

async fn send_bytes(app: &Router, uri: &str, token: &str, body: Vec<u8>) -> Reply {
    let req = Request::post(uri)
        .cred(&Cred::bearer(token))
        .header("content-type", pyn_pack::CONTENT_TYPE)
        .body(Body::from(body))
        .unwrap();
    let r = app.clone().oneshot(req).await.unwrap();
    let (parts, body) = r.into_parts();
    Reply {
        status: parts.status,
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

struct Built {
    id: ObjectId,
    raw: Vec<u8>,
    trees: Vec<(ObjectId, Vec<u8>)>,
}

fn blob_id(text: &str) -> ObjectId {
    hash_object(Algorithm::Sha256, Kind::Blob, text.as_bytes()).unwrap()
}

fn build(files: &[(&str, &str)], parents: Vec<ObjectId>, n: i64) -> Built {
    let tree = tree_of(
        files
            .iter()
            .map(|(p, text)| TreeChange {
                path: RepoPath::from_stored(*p).unwrap(),
                mode: FileMode::Regular,
                id: blob_id(text),
                removed: false,
            })
            .collect(),
    )
    .unwrap();
    let who = Signature {
        name: b"carol".to_vec(),
        email: b"carol@example.test".to_vec(),
        time: 1_790_000_000 + n,
        offset_minutes: 0,
    };
    let raw = pyn_object::Commit {
        tree: tree.root,
        parents,
        author: who.clone(),
        committer: who,
        extra_headers: vec![],
        message: format!("commit {n}\n").into_bytes(),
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

fn object(id: &ObjectId, body: &[u8]) -> Value {
    json!({"id": id.to_hex(), "data": STANDARD.encode(body)})
}

fn push_body(b: &Built, branch: Option<&str>) -> Value {
    json!({
        "branch": branch,
        "commits": [object(&b.id, &b.raw)],
        "trees": b.trees.iter().map(|(id, body)| object(id, body)).collect::<Vec<_>>(),
    })
}

fn packed(blobs: &[&str], b: &Built) -> Vec<u8> {
    use pyn_pack::FrameKind;
    let mut w = pyn_pack::PackWriter::new(Vec::new()).unwrap();
    for text in blobs {
        w.object(FrameKind::Blob, text.as_bytes()).unwrap();
    }
    for (_, tree) in &b.trees {
        w.object(FrameKind::Tree, tree).unwrap();
    }
    w.object(FrameKind::Commit, &b.raw).unwrap();
    w.finish().unwrap()
}

/// `alice` owns `game` and administers it; `bob` writes and `rita` reviews.
struct World {
    app: Router,
    alice: String,
    bob: String,
    rita: String,
}

impl World {
    async fn new() -> Self {
        Self::on(app()).await
    }

    async fn on(app: Router) -> Self {
        let (alice, bob, rita) = (
            sign_up(&app, "alice").await,
            sign_up(&app, "bob").await,
            sign_up(&app, "rita").await,
        );
        let r = send(
            &app,
            "POST",
            "/v1/repos",
            &alice,
            Some(json!({"starter_policy": false, "name": "game"})),
        )
        .await;
        assert_eq!(r.status, StatusCode::CREATED);
        for who in ["bob", "rita"] {
            let r = send(
                &app,
                "PUT",
                &format!("/v1/repos/alice/game/members/{who}"),
                &alice,
                Some(json!({"role": "writer"})),
            )
            .await;
            assert_eq!(r.status, StatusCode::NO_CONTENT);
        }
        Self {
            app,
            alice,
            bob,
            rita,
        }
    }

    async fn call(&self, method: &str, route: &str, token: &str, body: Value) -> Reply {
        let uri = format!("/v1/repos/alice/game{route}");
        send(&self.app, method, &uri, token, Some(body)).await
    }

    async fn upload(&self, text: &str) -> String {
        let req = Request::put("/v1/repos/alice/game/objects")
            .cred(&Cred::bearer(&self.bob))
            .body(Body::from(text.to_string()))
            .unwrap();
        let r = self.app.clone().oneshot(req).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let bytes = r.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice::<api::PutObjectResponse>(&bytes)
            .unwrap()
            .content
    }
}

/// pyn#1747 over HTTP: with approvals required, every route that moves the default branch refuses a writer who is not
/// an administrator, and the pull request merge takes the change once it is approved.
#[tokio::test]
async fn every_route_to_the_default_branch_holds_the_review_rule() {
    let w = World::new().await;
    let a = w.upload("a").await;
    for text in ["b", "c"] {
        w.upload(text).await;
    }
    let base = build(&[("Source/a.txt", "a")], Vec::new(), 1);
    w.call("POST", "/push", &w.bob, push_body(&base, None))
        .await
        .ok("first push");
    w.call(
        "PUT",
        "/review-rule",
        &w.alice,
        json!({"required_approvals": 1, "dismiss_stale_approvals": true, "block_on_requested_changes": false}),
    )
    .await
    .ok("review rule");

    let next = build(
        &[("Source/a.txt", "a"), ("Source/b.txt", "b")],
        vec![base.id],
        2,
    );
    let refusals = [
        ("/push", w.call("POST", "/push", &w.bob, push_body(&next, None)).await),
        (
            "/push/packed",
            send_bytes(&w.app, "/v1/repos/alice/game/push/packed", &w.bob, packed(&["b"], &next)).await,
        ),
        (
            "/checkin",
            w.call(
                "POST",
                "/checkin",
                &w.bob,
                json!({"path": "Source/c.txt", "content": a, "base_revision": null, "message": "c"}),
            )
            .await,
        ),
        (
            "/changesets",
            w.call(
                "POST",
                "/changesets",
                &w.bob,
                json!({"entries": [{"path": "Source/c.txt", "content": a, "base_revision": null}], "message": "c"}),
            )
            .await,
        ),
    ];
    for (route, r) in refusals {
        r.refused(StatusCode::CONFLICT, "review_required", route);
    }

    w.call(
        "POST",
        "/branches",
        &w.bob,
        json!({"name": "f", "start": "main"}),
    )
    .await
    .ok("branch");
    w.call("POST", "/push", &w.bob, push_body(&next, Some("f")))
        .await
        .ok("push to a branch the rule does not cover");
    w.call("POST", "/merge", &w.bob, json!({"source": "f"}))
        .await
        .refused(StatusCode::CONFLICT, "review_required", "/merge");
    w.call(
        "POST",
        "/pulls",
        &w.bob,
        json!({"title": "b", "body": "", "head": "f"}),
    )
    .await
    .ok("pull request");
    w.call("POST", "/pulls/1/merge", &w.bob, json!({}))
        .await
        .refused(
            StatusCode::CONFLICT,
            "pull_approvals_required",
            "unapproved pull request",
        );
    w.call(
        "POST",
        "/pulls/1/reviews",
        &w.rita,
        json!({"state": "approve", "body": ""}),
    )
    .await
    .ok("approval");
    w.call("POST", "/pulls/1/merge", &w.bob, json!({}))
        .await
        .ok("approved pull request");

    let more = build(
        &[
            ("Source/a.txt", "a"),
            ("Source/b.txt", "b"),
            ("Source/c.txt", "c"),
        ],
        vec![next.id],
        3,
    );
    w.call("POST", "/push", &w.alice, push_body(&more, None))
        .await
        .ok("an administrator writes directly");
}

/// pyn#1752 over HTTP: a push, packed or not, of a path no client can write is refused whole.
#[tokio::test]
async fn a_push_of_a_path_no_client_can_write_is_refused_on_every_push_route() {
    let w = World::new().await;
    for text in ["a", "x"] {
        w.upload(text).await;
    }
    for (n, bad) in [
        ".pyn",
        ".pyn/local_only/config.toml",
        ".pyn/Local_Only/config.toml",
        ".pyn/local_only./config.toml",
        ".pyn/LOCAL_~1/config.toml",
        ".pyn/PYN.toml",
        "Content/CON.uasset",
        "a:b",
    ]
    .into_iter()
    .enumerate()
    {
        let commit = build(&[("Source/a.txt", "a"), (bad, "x")], Vec::new(), n as i64);
        w.call("POST", "/push", &w.bob, push_body(&commit, None))
            .await
            .refused(StatusCode::BAD_REQUEST, "invalid_path", bad);
        send_bytes(
            &w.app,
            "/v1/repos/alice/game/push/packed",
            &w.bob,
            packed(&["a", "x"], &commit),
        )
        .await
        .refused(StatusCode::BAD_REQUEST, "invalid_path", bad);
    }
    let r = send(
        &w.app,
        "GET",
        "/v1/repos/alice/game/commits",
        &w.alice,
        None,
    )
    .await;
    assert!(r.json::<api::CommitPage>().commits.is_empty());

    let shared = build(
        &[(".pyn/CODEOWNERS", "x"), ("Source/a.txt", "a")],
        Vec::new(),
        9,
    );
    w.call("POST", "/push", &w.bob, push_body(&shared, None))
        .await
        .ok("any other file of the pyn folder");
}

/// pyn#2383 over HTTP: a path no client can write, already in history, is removed by `/changesets`.
#[tokio::test]
async fn a_changeset_removes_a_path_no_client_can_write() {
    use pyn_core::MetadataStore;
    use pyn_core::{ChangesetItem, Mode, NewRevision, Person, RepoPath, UserId};
    let meta = Arc::new(MemoryMetadataStore::new());
    let w = World::on(app_on(meta.clone())).await;
    w.upload("legacy").await;
    let owner = UserId::new("alice");
    let repo = meta.find_repo(&owner, "game").await.unwrap().unwrap().id;
    let old = RepoPath::from_stored("sub/.pyn/local_only/state").unwrap();
    let now = chrono::Utc::now();
    let item = ChangesetItem {
        revision: NewRevision {
            path: old.clone(),
            content: blob_id("legacy"),
            file_mode: FileMode::Regular,
            author: owner.clone(),
            person: Person::for_user(&owner, None),
            message: "legacy".into(),
            created_at: now,
            restored_from: None,
            mode: Mode::Shared,
            deleted: false,
            size: 6,
            changeset: None,
            from_client: false,
            pieces: Vec::new(),
        },
        expected_head: None.into(),
        lock_holder: None,
    };
    meta.commit_changeset_on(&repo, "main", vec![item], now, None)
        .await
        .unwrap();
    let head = meta
        .get_branch(&repo, "main")
        .await
        .unwrap()
        .unwrap()
        .head
        .unwrap();
    w.call(
        "POST",
        "/changesets",
        &w.bob,
        json!({"entries": [], "deletions": [{"path": old.as_str(), "base_commit": head.to_hex()}], "message": "remove it"}),
    )
    .await
    .ok("removing a path no client can write");
}

/// pyn#1751 over HTTP: `/merge` refuses to fast-forward a path someone else has locked, and lands once it is free.
#[tokio::test]
async fn the_merge_route_refuses_moving_a_path_someone_else_locked() {
    let w = World::new().await;
    let hero = "Content/hero.fbx";
    w.call("POST", "/checkout", &w.alice, json!({"path": hero}))
        .await
        .ok("lock to create");
    let base = build(&[(hero, "v1")], Vec::new(), 1);
    let r = send_bytes(
        &w.app,
        "/v1/repos/alice/game/push/packed",
        &w.alice,
        packed(&["v1"], &base),
    )
    .await;
    r.ok("first push");
    // A first push lists no revision: the file's first one is r1.
    let r1 = 1;
    w.call(
        "POST",
        "/branches",
        &w.alice,
        json!({"name": "f", "start": "main"}),
    )
    .await
    .ok("branch");
    w.call(
        "POST",
        "/checkout",
        &w.alice,
        json!({"path": hero, "base_revision": r1, "branch": "f"}),
    )
    .await
    .ok("lock on f");
    let v2 = build(&[(hero, "v2")], vec![base.id], 2);
    send_bytes(
        &w.app,
        "/v1/repos/alice/game/push/packed?branch=f",
        &w.alice,
        packed(&["v2"], &v2),
    )
    .await
    .ok("push to f");
    w.call(
        "POST",
        "/checkout",
        &w.bob,
        json!({"path": hero, "base_revision": r1}),
    )
    .await
    .ok("bob locks it on main");

    w.call("POST", "/merge", &w.rita, json!({"source": "f"}))
        .await
        .refused(StatusCode::CONFLICT, "lock_held", "/merge over bob's lock");
    w.call("POST", "/release", &w.bob, json!({"path": hero}))
        .await
        .ok("release");
    w.call("POST", "/merge", &w.rita, json!({"source": "f"}))
        .await
        .ok("/merge once the path is free");
}
