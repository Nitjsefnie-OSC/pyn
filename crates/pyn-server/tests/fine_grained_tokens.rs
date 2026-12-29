//! Fine-grained tokens over HTTP: owner, expiry, repository access, grants and what a token may reach.

use crate::cred;
use cred::{Cred, WithCred};
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use pyn_core::memory::{
    MemoryAccessStore, MemoryAuditStore, MemoryMetadataStore, MemoryObjectStore,
};
use pyn_core::{
    AccessConfig, AccessService, AuthProvider, RegistrationMode, Repositories, Rules, SystemClock,
    UserId,
};
use pyn_proto as api;
use pyn_server::auth::{BearerAuth, DevHeaderAuth};
use pyn_server::{AppState, router};
use serde_json::{Value, json};
use tower::ServiceExt;

const PASSWORD: &str = "correct horse battery";

async fn server() -> Router {
    let clock = Arc::new(SystemClock);
    let objects = Arc::new(MemoryObjectStore::new());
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
            require_email_verification: false,
            ..AccessConfig::default()
        })
        .with_registry(meta.clone())
        .with_audit(audit.clone()),
    );
    access.admin_for_tests(&UserId::new("root")).await.unwrap();
    let repos = Arc::new(Repositories::new(
        meta,
        objects.clone(),
        audit,
        access.clone(),
        clock,
        Rules::from_toml("[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\"]\n")
            .unwrap(),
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

    fn is(&self, status: StatusCode, code: &str) -> bool {
        self.status == status && self.json::<api::ErrorBody>().code == code
    }
}

async fn send(app: &Router, who: &str, method: &str, uri: &str, body: Option<Value>) -> Reply {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .cred(&Cred::who(who))
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap();
    let r = app.clone().oneshot(req).await.unwrap();
    Reply {
        status: r.status(),
        body: r.into_body().collect().await.unwrap().to_bytes().to_vec(),
    }
}

/// Signs `name` up and returns a sign-in token.
async fn account(app: &Router, name: &str) -> String {
    let body = json!({"username": name, "password": PASSWORD});
    send(app, "root", "POST", "/v1/register", Some(body.clone())).await;
    let r = send(app, "root", "POST", "/v1/login", Some(body)).await;
    r.json::<api::CreatedToken>().token
}

async fn repo(app: &Router, who: &str, owner: &str, name: &str, visibility: &str) {
    let body = json!({"owner": owner, "name": name, "visibility": visibility});
    let r = send(app, who, "POST", "/v1/repos", Some(body)).await;
    assert_eq!(r.status, StatusCode::CREATED, "{owner}/{name}");
}

fn body(owner: &str, mode: &str, repos: &[&str], permissions: &[(&str, &str)]) -> Value {
    json!({"starter_policy": false,
        "name": "ci",
        "owner": owner,
        "repository_access": {"mode": mode, "repos": repos},
        "permissions": permissions
            .iter()
            .map(|(resource, level)| json!({"resource": resource, "level": level}))
            .collect::<Vec<_>>(),
    })
}

async fn create(app: &Router, who: &str, req: Value) -> Reply {
    send(app, who, "POST", "/v1/tokens", Some(req)).await
}

async fn status(app: &Router, token: &str, method: &str, uri: &str) -> StatusCode {
    send(app, token, method, uri, None).await.status
}

struct World {
    app: Router,
    alice: String,
    bob: String,
}

/// alice owns `alice/game` and `alice/lobby` (private) and the organization `acme` with `acme/tools`; bob is a
/// member of `acme` and owns the public `bob/open`.
async fn world() -> World {
    let app = server().await;
    let (alice, bob) = (account(&app, "alice").await, account(&app, "bob").await);
    repo(&app, &alice, "alice", "game", "private").await;
    repo(&app, &alice, "alice", "lobby", "private").await;
    repo(&app, &bob, "bob", "open", "public").await;
    let r = send(
        &app,
        &alice,
        "POST",
        "/v1/orgs",
        Some(json!({"name": "acme"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let r = send(
        &app,
        &alice,
        "POST",
        "/v1/orgs/acme/members",
        Some(json!({"user": "bob"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    let r = send(&app, &bob, "POST", "/v1/me/invitations/acme/accept", None).await;
    assert_eq!(r.status, StatusCode::OK);
    repo(&app, &alice, "acme", "tools", "private").await;
    World { app, alice, bob }
}

#[tokio::test]
async fn a_token_body_takes_owners_and_names_as_typed() {
    let w = world().await;
    let r = create(
        &w.app,
        &w.alice,
        body("ACME", "selected", &["Acme/ Tools"], WRITE),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let info = r.json::<api::CreatedToken>().info;
    assert_eq!(info.owner, "acme");
    assert_eq!(info.repository_access.repos, ["acme/tools"]);
}

const WRITE: &[(&str, &str)] = &[("contents", "write"), ("locks", "write")];

#[tokio::test]
async fn a_token_carries_its_owner_access_grants_and_a_thirty_day_default_expiry() {
    let w = world().await;
    let r = create(
        &w.app,
        &w.alice,
        body("alice", "selected", &["alice/game"], WRITE),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let made = r.json::<api::CreatedToken>();
    let info = made.info;
    assert_eq!(
        (info.owner.as_str(), info.user.as_str()),
        ("alice", "alice")
    );
    assert_eq!(info.repository_access.mode, "selected");
    assert_eq!(info.repository_access.repos, ["alice/game"]);
    let grants: Vec<_> = info
        .permissions
        .iter()
        .map(|p| (p.resource.as_str(), p.level.as_str()))
        .collect();
    assert_eq!(
        grants,
        [
            ("metadata", "read"),
            ("contents", "write"),
            ("locks", "write")
        ],
        "metadata read is implied"
    );
    assert!(!info.sign_in);
    let days = (info.expires_at.unwrap() - info.created_at).num_days();
    assert!((29..=30).contains(&days), "{days}");

    let mut never = body("alice", "all", &[], WRITE);
    never["never"] = json!(true);
    let r = create(&w.app, &w.alice, never).await;
    let capped = r.json::<api::CreatedToken>().info.expires_at;
    let r = send(&w.app, &w.alice, "GET", "/v1/tokens", None).await;
    let sign_in = r
        .json::<Vec<api::TokenInfo>>()
        .into_iter()
        .find(|t| t.sign_in);
    assert_eq!(
        capped,
        sign_in.unwrap().expires_at,
        "a token minted by a sign-in token never outlives it"
    );

    let at = chrono::Utc::now() + chrono::Duration::days(7);
    let mut dated = body("alice", "all", &[], WRITE);
    dated["expires_at"] = json!(at);
    let r = create(&w.app, &w.alice, dated).await;
    assert_eq!(r.json::<api::CreatedToken>().info.expires_at, Some(at));

    let mut both = body("alice", "all", &[], WRITE);
    both["never"] = json!(true);
    both["expires_at"] = json!(at);
    let r = create(&w.app, &w.alice, both).await;
    assert!(r.is(StatusCode::BAD_REQUEST, "invalid_request"));

    let r = send(&w.app, &w.alice, "GET", "/v1/tokens", None).await;
    let listed = r.json::<Vec<api::TokenInfo>>();
    assert!(
        listed
            .iter()
            .any(|t| t.sign_in && t.repository_access.mode == "all")
    );
    assert_eq!(listed.iter().filter(|t| !t.sign_in).count(), 3);
}

#[tokio::test]
async fn invalid_requests_are_refused_with_existing_codes() {
    let w = world().await;
    let bad = [
        body("alice", "everything", &[], WRITE),
        body("alice", "all", &[], &[("billing", "read")]),
        body("alice", "all", &[], &[("contents", "owner")]),
        body("alice", "all", &[], &[("contents", "admin")]),
        body("alice", "all", &[], &[("audit", "write")]),
        body(
            "alice",
            "all",
            &[],
            &[("contents", "write"), ("policy", "read")],
        ),
        body(
            "alice",
            "all",
            &[],
            &[("contents", "read"), ("contents", "write")],
        ),
        body("alice", "all", &[], &[]),
        body("alice", "public", &[], WRITE),
        body("alice", "all", &["alice/game"], WRITE),
        body("alice", "selected", &[], WRITE),
        body("alice", "selected", &["acme/tools"], WRITE),
        body(
            "alice",
            "all",
            &[],
            &[("contents", "read"), ("issues", "read")],
        ),
    ];
    for (n, req) in bad.into_iter().enumerate() {
        let r = create(&w.app, &w.alice, req).await;
        assert!(
            r.is(StatusCode::BAD_REQUEST, "invalid_request"),
            "{n}: {:?}",
            r.status
        );
    }
    let r = create(&w.app, &w.alice, body("bob", "all", &[], WRITE)).await;
    assert!(r.is(StatusCode::FORBIDDEN, "not_org_member"));
    let r = create(&w.app, &w.bob, body("acme", "all", &[], WRITE)).await;
    assert!(
        r.is(StatusCode::FORBIDDEN, "forbidden"),
        "a member with no role in any of the organization's repositories gets a useless token refused"
    );
    let r = send(
        &w.app,
        &w.alice,
        "PUT",
        "/v1/repos/acme/tools/members/bob",
        Some(json!({"role": "writer"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let r = create(&w.app, &w.bob, body("acme", "all", &[], WRITE)).await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "a member may create tokens for the organization"
    );
    let r = create(
        &w.app,
        &w.alice,
        body("alice", "selected", &["alice/nope"], WRITE),
    )
    .await;
    assert!(r.is(StatusCode::NOT_FOUND, "repo_not_found"));
}

#[tokio::test]
async fn a_token_reaches_only_repositories_its_owner_owns_and_its_access_covers() {
    let w = world().await;
    let mint = |owner: &'static str, mode: &'static str, repos: &'static [&'static str]| {
        let (app, alice) = (w.app.clone(), w.alice.clone());
        async move {
            let r = create(&app, &alice, body(owner, mode, repos, WRITE)).await;
            r.json::<api::CreatedToken>().token
        }
    };
    let reads = |token: String| {
        let app = w.app.clone();
        async move {
            let mut out = Vec::new();
            for uri in [
                "/v1/repos/alice/game/files",
                "/v1/repos/alice/lobby/files",
                "/v1/repos/acme/tools/files",
            ] {
                out.push(status(&app, &token, "GET", uri).await == StatusCode::OK);
            }
            out
        }
    };
    assert_eq!(
        reads(mint("alice", "selected", &["alice/game"]).await).await,
        [true, false, false]
    );
    assert_eq!(
        reads(mint("alice", "all", &[]).await).await,
        [true, true, false]
    );
    assert_eq!(
        reads(mint("acme", "all", &[]).await).await,
        [false, false, true]
    );
    let public = create(&w.app, &w.alice, body("alice", "public", &[], &[])).await;
    assert_eq!(
        reads(public.json::<api::CreatedToken>().token).await,
        [false, false, false]
    );
}

#[tokio::test]
async fn a_token_reads_public_repositories_but_never_changes_them() {
    let w = world().await;
    let r = create(&w.app, &w.alice, body("alice", "all", &[], WRITE)).await;
    let token = r.json::<api::CreatedToken>().token;
    assert_eq!(
        status(&w.app, &token, "GET", "/v1/repos/bob/open/files").await,
        StatusCode::OK,
        "public repositories stay readable"
    );
    let upload = |repo: &'static str| {
        let (app, token) = (w.app.clone(), token.clone());
        async move {
            let req = Request::builder()
                .method("PUT")
                .uri(format!("/v1/repos/{repo}/objects"))
                .cred(&Cred::bearer(&token))
                .body(Body::from("hello"))
                .unwrap();
            app.oneshot(req).await.unwrap().status()
        }
    };
    assert_eq!(
        upload("alice/game").await,
        StatusCode::OK,
        "its own repositories are writable"
    );
    let refused = upload("bob/open").await;
    assert!(
        refused.is_client_error(),
        "no writes to a public repository the token does not cover: {refused}"
    );
}

#[tokio::test]
async fn a_token_cannot_hold_more_than_its_creator_and_demotion_narrows_it() {
    let w = world().await;
    let r = send(
        &w.app,
        &w.alice,
        "PUT",
        "/v1/repos/acme/tools/members/bob",
        Some(json!({"role": "reader"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let r = create(
        &w.app,
        &w.bob,
        body("acme", "selected", &["acme/tools"], WRITE),
    )
    .await;
    assert!(
        r.is(StatusCode::FORBIDDEN, "forbidden"),
        "a reader cannot mint write grants"
    );
    let r = create(
        &w.app,
        &w.bob,
        body("acme", "selected", &["acme/tools"], &[("contents", "read")]),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let token = r.json::<api::CreatedToken>().token;
    assert_eq!(
        status(&w.app, &token, "GET", "/v1/repos/acme/tools/files").await,
        StatusCode::OK
    );
    let r = send(
        &w.app,
        &w.alice,
        "DELETE",
        "/v1/orgs/acme/members/bob",
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_eq!(
        status(&w.app, &token, "GET", "/v1/repos/acme/tools/files").await,
        StatusCode::NOT_FOUND,
        "a creator who lost the role leaves the token with nothing"
    );
}

#[tokio::test]
async fn only_a_sign_in_token_is_full_scope_even_beside_a_token_with_every_grant() {
    let w = world().await;
    let every = [
        ("metadata", "read"),
        ("contents", "write"),
        ("locks", "admin"),
        ("policy", "write"),
        ("members", "write"),
        ("administration", "write"),
        ("audit", "read"),
    ];
    let r = create(&w.app, &w.alice, body("alice", "all", &[], &every)).await;
    let fine = r.json::<api::CreatedToken>().token;
    for (method, uri, req) in [
        ("POST", "/v1/tokens", Some(body("alice", "all", &[], WRITE))),
        ("GET", "/v1/tokens", None),
        ("GET", "/v1/keys", None),
    ] {
        let r = send(&w.app, &fine, method, uri, req).await;
        assert!(r.is(StatusCode::FORBIDDEN, "forbidden"), "{method} {uri}");
    }
    let me = send(&w.app, &fine, "GET", "/v1/me", None).await;
    assert_eq!(me.json::<api::Account>().has_password, None);
    let me = send(&w.app, &w.alice, "GET", "/v1/me", None).await;
    assert_eq!(me.json::<api::Account>().has_password, Some(true));
    assert_eq!(
        status(&w.app, &w.alice, "GET", "/v1/tokens").await,
        StatusCode::OK
    );
    let r = send(&w.app, &w.alice, "GET", "/v1/tokens", None).await;
    let signed_in = r.json::<Vec<api::TokenInfo>>();
    let sign_in = signed_in.iter().find(|t| t.sign_in).unwrap();
    assert_eq!(sign_in.owner, "alice");
    assert_eq!(sign_in.repository_access.mode, "all");
    assert_eq!(sign_in.permissions.len(), 7);
}

async fn member_of_one_repository() -> World {
    let w = world().await;
    repo(&w.app, &w.alice, "acme", "design", "private").await;
    let r = send(
        &w.app,
        &w.alice,
        "PUT",
        "/v1/repos/acme/tools/members/bob",
        Some(json!({"role": "writer"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    w
}

#[tokio::test]
async fn an_organization_member_cannot_reach_a_repository_they_lack_through_a_token() {
    let w = member_of_one_repository().await;
    for repos in [&["acme/design"][..], &["acme/tools", "acme/design"][..]] {
        let r = create(&w.app, &w.bob, body("acme", "selected", repos, WRITE)).await;
        assert!(
            r.is(StatusCode::NOT_FOUND, "repo_not_found"),
            "a repository the creator cannot see does not exist for them: {repos:?}"
        );
    }
    let r = create(
        &w.app,
        &w.bob,
        body("acme", "selected", &["acme/tools"], WRITE),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);

    let r = create(&w.app, &w.bob, body("acme", "all", &[], WRITE)).await;
    assert_eq!(r.status, StatusCode::OK);
    let token = r.json::<api::CreatedToken>().token;
    assert_eq!(
        status(&w.app, &token, "GET", "/v1/repos/acme/tools/files").await,
        StatusCode::OK
    );
    let restore = json!({"path": "x", "revision": 1, "base_revision": 2, "confirm": "x@r2"});
    let by_token = send(
        &w.app,
        &token,
        "POST",
        "/v1/repos/acme/tools/restore",
        Some(restore.clone()),
    )
    .await;
    assert!(
        by_token.is(StatusCode::FORBIDDEN, "forbidden"),
        "restore is beyond the writer role: {:?}",
        by_token.status
    );
    let in_y = send(&w.app, &token, "GET", "/v1/repos/acme/design/files", None).await;
    let missing = send(&w.app, &token, "GET", "/v1/repos/acme/nope/files", None).await;
    assert!(missing.is(StatusCode::NOT_FOUND, "repo_not_found"));
    assert_eq!(
        (in_y.status, in_y.json::<api::ErrorBody>().code),
        (missing.status, missing.json::<api::ErrorBody>().code)
    );
    let r = send(
        &w.app,
        &token,
        "POST",
        "/v1/repos/acme/design/restore",
        Some(restore),
    )
    .await;
    assert!(r.is(StatusCode::NOT_FOUND, "repo_not_found"));
}

#[tokio::test]
async fn an_owner_makes_a_token_for_all_repositories_before_the_first_one() {
    let app = server().await;
    let dana = account(&app, "dana").await;
    let org = json!({"name": "studio"});
    let r = send(&app, &dana, "POST", "/v1/orgs", Some(org)).await;
    assert_eq!(r.status, StatusCode::CREATED);
    for owner in ["dana", "studio"] {
        for grant in [("contents", "read"), ("audit", "read"), ("locks", "admin")] {
            let r = create(&app, &dana, body(owner, "all", &[], &[grant])).await;
            let said = String::from_utf8_lossy(&r.body).into_owned();
            assert_eq!(r.status, StatusCode::OK, "{owner} {grant:?}: {said}");
        }
        let r = create(
            &app,
            &dana,
            body(owner, "all", &[], &[("contents", "read")]),
        )
        .await;
        let token = r.json::<api::CreatedToken>().token;
        repo(&app, &dana, owner, "game", "private").await;
        let files = format!("/v1/repos/{owner}/game/files");
        assert_eq!(status(&app, &token, "GET", &files).await, StatusCode::OK);
    }
}

#[tokio::test]
async fn a_refused_grant_names_the_permission_and_the_owner() {
    let w = member_of_one_repository().await;
    for (mode, repos, place) in [
        (
            "selected",
            vec!["acme/tools"],
            "every selected repository of acme",
        ),
        ("all", vec![], "at least one repository of acme"),
    ] {
        let r = create(
            &w.app,
            &w.bob,
            body("acme", mode, &repos, &[("audit", "read")]),
        )
        .await;
        assert!(r.is(StatusCode::FORBIDDEN, "forbidden"), "{mode}");
        assert_eq!(
            r.json::<api::ErrorBody>().message,
            format!("permission view_audit is required in {place}")
        );
    }

    let org = json!({"name": "empty"});
    let r = send(&w.app, &w.alice, "POST", "/v1/orgs", Some(org)).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let member = Some(json!({"user": "bob"}));
    let r = send(&w.app, &w.alice, "POST", "/v1/orgs/empty/members", member).await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    let accept = "/v1/me/invitations/empty/accept";
    assert_eq!(status(&w.app, &w.bob, "POST", accept).await, StatusCode::OK);
    let r = create(
        &w.app,
        &w.bob,
        body("empty", "all", &[], &[("contents", "read")]),
    )
    .await;
    assert!(
        r.is(StatusCode::FORBIDDEN, "forbidden"),
        "a member who is no owner holds nothing there yet"
    );
}

#[tokio::test]
async fn a_grant_the_creator_does_not_hold_is_refused_and_a_collaborators_token_stays_at_home() {
    let w = member_of_one_repository().await;
    let r = send(
        &w.app,
        &w.alice,
        "PUT",
        "/v1/repos/acme/tools/members/bob",
        Some(json!({"role": "reader"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    for grants in [
        &[("contents", "read"), ("locks", "write")][..],
        &[("contents", "read"), ("policy", "write")][..],
    ] {
        let r = create(
            &w.app,
            &w.bob,
            body("acme", "selected", &["acme/tools"], grants),
        )
        .await;
        assert!(r.is(StatusCode::FORBIDDEN, "forbidden"), "{grants:?}");
    }

    let r = send(
        &w.app,
        &w.alice,
        "PUT",
        "/v1/repos/alice/game/members/bob",
        Some(json!({"role": "writer"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let files = "/v1/repos/alice/game/files";
    assert_eq!(status(&w.app, &w.bob, "GET", files).await, StatusCode::OK);
    let r = create(
        &w.app,
        &w.bob,
        body("bob", "selected", &["alice/game"], WRITE),
    )
    .await;
    assert!(r.is(StatusCode::BAD_REQUEST, "invalid_request"));
    let r = create(
        &w.app,
        &w.bob,
        body("bob", "selected", &["bob/open"], WRITE),
    )
    .await;
    let token = r.json::<api::CreatedToken>().token;
    assert_eq!(
        status(&w.app, &token, "GET", files).await,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_lock_naming_a_base_commit_also_needs_contents_read() {
    let w = world().await;
    let r = create(
        &w.app,
        &w.alice,
        body("alice", "selected", &["alice/game"], &[("locks", "write")]),
    )
    .await;
    let locks_only = r.json::<api::CreatedToken>().token;
    let uri = "/v1/repos/alice/game/checkout";
    // Full length, so it cannot be a prefix of a commit the test made.
    let (bare, based) = (
        json!({"path": "Content/m.umap"}),
        json!({"path": "Content/m.umap", "base_commit": "0".repeat(64)}),
    );

    let r = send(&w.app, &locks_only, "POST", uri, Some(based.clone())).await;
    assert!(r.is(StatusCode::FORBIDDEN, "forbidden"), "{}", r.status);
    let r = send(&w.app, &w.alice, "POST", uri, Some(based)).await;
    assert!(
        r.is(StatusCode::NOT_FOUND, "commit_not_found"),
        "{}",
        r.status
    );

    let r = send(&w.app, &locks_only, "POST", uri, Some(bare)).await;
    assert_eq!(r.status, StatusCode::OK);
    let legacy = json!({"path": "Content/m.umap", "base_revision": null});
    let r = send(&w.app, &locks_only, "POST", uri, Some(legacy)).await;
    assert_eq!(r.status, StatusCode::OK);
}

#[tokio::test]
async fn a_token_holding_only_locks_read_lists_locks_and_reads_no_contents() {
    let w = world().await;
    let r = create(
        &w.app,
        &w.alice,
        body("alice", "selected", &["alice/game"], &[("locks", "read")]),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let token = r.json::<api::CreatedToken>().token;
    for uri in [
        "/v1/repos/alice/game/locks",
        "/v1/repos/alice/game/info/lfs/locks",
    ] {
        assert_eq!(
            status(&w.app, &token, "GET", uri).await,
            StatusCode::OK,
            "{uri}"
        );
    }
    for uri in [
        "/v1/repos/alice/game/files",
        "/v1/repos/alice/game/tree",
        "/v1/repos/alice/game/history",
    ] {
        assert_eq!(
            status(&w.app, &token, "GET", uri).await,
            StatusCode::FORBIDDEN,
            "{uri}"
        );
    }
}

const ED1: &str = include_str!("../../pyn-core/tests/fixtures/keys/ed1.pub");

fn owned(owner: &str, grants: &[(&str, &str)]) -> Value {
    body(owner, "public", &[], grants)
}

#[tokio::test]
async fn organization_and_account_grants_need_the_matching_owner() {
    let w = world().await;
    let r = create(&w.app, &w.alice, owned("acme", &[("org_members", "write")])).await;
    assert_eq!(r.status, StatusCode::OK);
    let info = r.json::<api::CreatedToken>().info;
    assert_eq!(info.owner, "acme");
    assert_eq!(info.repository_access.mode, "public");
    let grants: Vec<_> = info
        .permissions
        .iter()
        .map(|p| (p.resource.as_str(), p.level.as_str()))
        .collect();
    assert_eq!(
        grants,
        [("org_members", "write")],
        "no metadata without repositories"
    );

    let ok = [
        owned(
            "alice",
            &[("account_ssh_keys", "write"), ("account_locks", "read")],
        ),
        owned("acme", &[("org_teams", "read"), ("org_audit", "read")]),
        body(
            "acme",
            "all",
            &[],
            &[("contents", "write"), ("org_teams", "read")],
        ),
        body(
            "alice",
            "selected",
            &["alice/game"],
            &[("locks", "write"), ("account_profile", "write")],
        ),
    ];
    for (n, req) in ok.into_iter().enumerate() {
        let r = create(&w.app, &w.alice, req).await;
        assert_eq!(
            r.status,
            StatusCode::OK,
            "{n}: {}",
            String::from_utf8_lossy(&r.body)
        );
    }

    let bad = [
        owned("alice", &[("org_members", "read")]),
        owned("alice", &[("org_audit", "read")]),
        owned("acme", &[("account_profile", "write")]),
        owned("acme", &[("account_ssh_keys", "read")]),
        owned("acme", &[("account_locks", "read")]),
        owned("acme", &[("contents", "read")]),
        owned("alice", &[("locks", "read"), ("account_locks", "read")]),
        owned("acme", &[("org_audit", "write")]),
        owned("alice", &[("account_profile", "read")]),
        owned("alice", &[("account_locks", "write")]),
        owned("acme", &[("org_members", "admin")]),
        body("acme", "all", &[], &[("org_teams", "read")]),
        body(
            "alice",
            "selected",
            &["alice/game"],
            &[("account_ssh_keys", "read")],
        ),
    ];
    for (n, req) in bad.into_iter().enumerate() {
        let r = create(&w.app, &w.alice, req).await;
        assert!(
            r.is(StatusCode::BAD_REQUEST, "invalid_request"),
            "{n}: {} {}",
            r.status,
            String::from_utf8_lossy(&r.body)
        );
    }
    let carol = account(&w.app, "carol").await;
    let r = create(&w.app, &carol, owned("acme", &[("org_members", "read")])).await;
    assert!(
        r.is(StatusCode::FORBIDDEN, "not_org_member"),
        "an account outside the organization cannot make it a token"
    );
    let r = create(
        &w.app,
        &w.alice,
        owned("carol", &[("account_profile", "write")]),
    )
    .await;
    assert!(r.is(StatusCode::FORBIDDEN, "not_org_member"));
}

#[tokio::test]
async fn a_member_without_owner_rights_cannot_mint_owner_grants() {
    let w = world().await;
    for grant in [
        ("org_members", "write"),
        ("org_teams", "write"),
        ("org_administration", "write"),
        ("org_administration", "read"),
        ("org_audit", "read"),
    ] {
        let r = create(&w.app, &w.bob, owned("acme", &[grant])).await;
        assert!(r.is(StatusCode::FORBIDDEN, "not_org_owner"), "{grant:?}");
        let r = create(&w.app, &w.alice, owned("acme", &[grant])).await;
        assert_eq!(r.status, StatusCode::OK, "an owner may mint {grant:?}");
    }
    for grant in [("org_members", "read"), ("org_teams", "read")] {
        let r = create(&w.app, &w.bob, owned("acme", &[grant])).await;
        assert_eq!(r.status, StatusCode::OK, "a member may mint {grant:?}");
    }
    let r = create(
        &w.app,
        &w.bob,
        owned("bob", &[("account_profile", "write")]),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
}

#[tokio::test]
async fn an_organization_token_acts_with_its_grants_and_its_creators_current_role() {
    let w = world().await;
    let r = send(
        &w.app,
        &w.alice,
        "PATCH",
        "/v1/orgs/acme/members/bob",
        Some(json!({"role": "owner"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let grants = [("org_teams", "write"), ("org_members", "read")];
    let token = create(&w.app, &w.bob, owned("acme", &grants))
        .await
        .json::<api::CreatedToken>()
        .token;
    let team = |slug: &str| Some(json!({"name": slug}));
    let r = send(&w.app, &token, "POST", "/v1/orgs/acme/teams", team("ops")).await;
    assert_eq!(r.status, StatusCode::CREATED);
    for uri in ["/v1/orgs/acme/members", "/v1/orgs/acme/teams"] {
        assert_eq!(
            status(&w.app, &token, "GET", uri).await,
            StatusCode::OK,
            "{uri}"
        );
    }
    for (method, uri) in [
        ("GET", "/v1/orgs/acme/audit"),
        ("GET", "/v1/orgs/acme/repo-policy"),
        ("DELETE", "/v1/orgs/acme/members/bob"),
        ("DELETE", "/v1/orgs/acme"),
        ("GET", "/v1/orgs/acme2/members"),
    ] {
        assert_eq!(
            status(&w.app, &token, method, uri).await,
            StatusCode::FORBIDDEN,
            "{method} {uri}: a grant it does not hold"
        );
    }

    let r = send(
        &w.app,
        &w.alice,
        "PATCH",
        "/v1/orgs/acme/members/bob",
        Some(json!({"role": "member"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let r = send(&w.app, &token, "POST", "/v1/orgs/acme/teams", team("qa")).await;
    assert!(
        r.is(StatusCode::FORBIDDEN, "not_org_owner"),
        "demotion narrows the token"
    );
    assert_eq!(
        status(&w.app, &token, "GET", "/v1/orgs/acme/members").await,
        StatusCode::OK,
        "a member may still list"
    );
}

#[tokio::test]
async fn a_token_owned_by_one_organization_does_not_reach_another() {
    let w = world().await;
    let r = send(
        &w.app,
        &w.alice,
        "POST",
        "/v1/orgs",
        Some(json!({"name": "beta"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let token = create(&w.app, &w.alice, owned("beta", &[("org_members", "write")]))
        .await
        .json::<api::CreatedToken>()
        .token;
    assert_eq!(
        status(&w.app, &token, "GET", "/v1/orgs/beta/members").await,
        StatusCode::OK
    );
    assert_eq!(
        status(&w.app, &token, "GET", "/v1/orgs/acme/members").await,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn an_account_token_edits_its_own_account_and_never_reaches_credentials() {
    let w = world().await;
    let grants = [
        ("account_profile", "write"),
        ("account_ssh_keys", "write"),
        ("account_locks", "read"),
    ];
    let token = create(&w.app, &w.alice, owned("alice", &grants))
        .await
        .json::<api::CreatedToken>()
        .token;
    let t = token.as_str();
    let r = send(
        &w.app,
        t,
        "PUT",
        "/v1/me/profile",
        Some(json!({"bio": "hi", "links": []})),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let r = send(&w.app, t, "POST", "/v1/keys", Some(json!({"key": ED1}))).await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let key = r.json::<api::SshKeyInfo>();
    let r = send(&w.app, t, "GET", "/v1/keys", None).await;
    assert_eq!(r.json::<Vec<api::SshKeyInfo>>().len(), 1);
    assert_eq!(
        status(&w.app, t, "GET", "/v1/keys?user=bob").await,
        StatusCode::FORBIDDEN,
        "another account's keys stay out of reach"
    );
    assert_eq!(
        status(
            &w.app,
            t,
            "DELETE",
            &format!("/v1/keys/{}?user=bob", key.id)
        )
        .await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        status(&w.app, t, "DELETE", &format!("/v1/keys/{}", key.id)).await,
        StatusCode::NO_CONTENT
    );

    for (method, uri) in [
        ("GET", "/v1/tokens"),
        ("POST", "/v1/tokens"),
        ("DELETE", "/v1/tokens/ghost"),
        ("PUT", "/v1/me/password"),
        ("GET", "/v1/me/identities"),
        ("DELETE", "/v1/me/identities/ghost"),
        ("POST", "/v1/oidc/link"),
        ("PUT", "/v1/me/username"),
        ("GET", "/v1/me/emails"),
        ("POST", "/v1/account/deletion"),
        ("GET", "/v1/orgs"),
        ("POST", "/v1/orgs"),
        ("POST", "/v1/repos"),
        ("GET", "/v1/me/invitations"),
        ("GET", "/v1/admin/audit"),
        ("GET", "/v1/admin/users"),
    ] {
        let status = send(&w.app, t, method, uri, Some(json!({}))).await.status;
        assert!(
            status == StatusCode::FORBIDDEN || status == StatusCode::UNAUTHORIZED,
            "{method} {uri}: {status}"
        );
    }
}

#[tokio::test]
async fn account_locks_lists_the_creators_locks_across_repositories() {
    let w = world().await;
    let r = send(
        &w.app,
        &w.alice,
        "POST",
        "/v1/repos/alice/game/checkout",
        Some(json!({"path": "Content/held.umap"})),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let listed = |token: String| {
        let app = w.app.clone();
        async move {
            let r = send(&app, &token, "GET", "/v1/me/locks", None).await;
            assert_eq!(r.status, StatusCode::OK);
            r.json::<api::MyLockPage>().locks.len()
        }
    };
    let lobby = create(
        &w.app,
        &w.alice,
        body("alice", "selected", &["alice/lobby"], &[("locks", "read")]),
    )
    .await
    .json::<api::CreatedToken>()
    .token;
    assert_eq!(
        listed(lobby).await,
        0,
        "a repository token sees its repositories only"
    );
    let account = create(
        &w.app,
        &w.alice,
        owned("alice", &[("account_locks", "read")]),
    )
    .await
    .json::<api::CreatedToken>()
    .token;
    assert_eq!(listed(account.clone()).await, 1);
    let held = send(
        &w.app,
        &w.alice,
        "POST",
        "/v1/repos/alice/game/release",
        Some(json!({"path": "Content/held.umap"})),
    )
    .await;
    assert_eq!(held.status, StatusCode::NO_CONTENT);
    assert_eq!(listed(account).await, 0);
}

#[tokio::test]
async fn a_personal_token_with_repository_administration_write_reaches_no_organization_route() {
    let w = world().await;
    let admin = create(
        &w.app,
        &w.alice,
        body(
            "alice",
            "all",
            &[],
            &[("contents", "read"), ("administration", "write")],
        ),
    )
    .await
    .json::<api::CreatedToken>()
    .token;
    let rule = "/v1/orgs/acme/repo-policy/rules/allow/user/bob";
    for (method, uri) in [
        ("DELETE", "/v1/orgs/acme"),
        ("POST", "/v1/orgs/acme/members"),
        ("PATCH", "/v1/orgs/acme/members/bob"),
        ("DELETE", "/v1/orgs/acme/members/bob"),
        ("GET", "/v1/orgs/acme/invitations"),
        ("DELETE", "/v1/orgs/acme/invitations/bob"),
        ("GET", "/v1/orgs/acme/members"),
        ("GET", "/v1/orgs/acme/audit"),
        ("GET", "/v1/orgs/acme/settings"),
        ("PUT", "/v1/orgs/acme/settings"),
        ("GET", "/v1/orgs/acme/repo-policy"),
        ("PUT", "/v1/orgs/acme/repo-policy"),
        ("PUT", rule),
        ("DELETE", rule),
        ("GET", "/v1/orgs/acme/teams"),
        ("POST", "/v1/orgs/acme/teams"),
        ("GET", "/v1/orgs/acme/teams/x"),
        ("PATCH", "/v1/orgs/acme/teams/x"),
        ("DELETE", "/v1/orgs/acme/teams/x"),
        ("PUT", "/v1/orgs/acme/teams/x/members/bob"),
        ("DELETE", "/v1/orgs/acme/teams/x/members/bob"),
        ("PUT", "/v1/orgs/acme/profile"),
    ] {
        let r = send(&w.app, &admin, method, uri, Some(json!({}))).await;
        assert!(r.is(StatusCode::FORBIDDEN, "forbidden"), "{method} {uri}");
    }
    let r = send(
        &w.app,
        &admin,
        "POST",
        "/v1/orgs",
        Some(json!({"name": "beta"})),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::CREATED,
        "creating an organization keeps its reach"
    );
}

#[tokio::test]
async fn can_delete_follows_the_delete_rule_with_token_narrowing_and_organization_owners() {
    let w = world().await;
    let can_delete = |token: String, repo: &'static str| {
        let app = w.app.clone();
        async move {
            let r = send(&app, &token, "GET", &format!("/v1/repos/{repo}/me"), None).await;
            assert_eq!(r.status, StatusCode::OK, "{repo}");
            r.json::<api::Me>().can_delete
        }
    };
    assert!(can_delete(w.alice.clone(), "alice/game").await);
    assert!(can_delete(w.alice.clone(), "acme/tools").await);

    let mint = |grants: &'static [(&'static str, &'static str)]| {
        let (app, alice) = (w.app.clone(), w.alice.clone());
        async move {
            let r = create(
                &app,
                &alice,
                body("alice", "selected", &["alice/game"], grants),
            )
            .await;
            r.json::<api::CreatedToken>().token
        }
    };
    let narrow = mint(&[("contents", "read")]).await;
    assert!(!can_delete(narrow.clone(), "alice/game").await);
    let r = send(&w.app, &narrow, "DELETE", "/v1/repos/alice/game", None).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let admin = mint(&[("administration", "write")]).await;
    assert!(can_delete(admin, "alice/game").await);

    let r = send(
        &w.app,
        &w.alice,
        "PUT",
        "/v1/repos/acme/tools/members/bob",
        Some(json!({"role": "admin"})),
    )
    .await;
    assert!(r.status.is_success(), "{:?}", r.status);
    assert!(!can_delete(w.bob.clone(), "acme/tools").await);
    let r = send(&w.app, &w.bob, "DELETE", "/v1/repos/acme/tools", None).await;
    assert!(r.is(StatusCode::FORBIDDEN, "not_org_owner"));

    let r = send(
        &w.app,
        &w.alice,
        "PATCH",
        "/v1/orgs/acme/members/bob",
        Some(json!({"role": "owner"})),
    )
    .await;
    assert!(r.status.is_success(), "{:?}", r.status);
    assert!(can_delete(w.bob.clone(), "acme/tools").await);
    let r = send(&w.app, &w.bob, "DELETE", "/v1/repos/acme/tools", None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn a_token_listing_names_no_repository_its_user_can_no_longer_see() {
    let w = member_of_one_repository().await;
    let r = create(
        &w.app,
        &w.bob,
        body("acme", "selected", &["acme/tools"], WRITE),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let repos_of = |app: Router, who: String| async move {
        let r = send(&app, &who, "GET", "/v1/tokens", None).await;
        r.json::<Vec<api::TokenInfo>>()
            .into_iter()
            .find(|t| t.name == "ci")
            .unwrap()
            .repository_access
            .repos
    };
    assert_eq!(repos_of(w.app.clone(), w.bob.clone()).await, ["acme/tools"]);

    let r = send(
        &w.app,
        &w.alice,
        "DELETE",
        "/v1/orgs/acme/members/bob",
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let r = send(
        &w.app,
        &w.alice,
        "PATCH",
        "/v1/repos/acme/tools",
        Some(json!({"name": "secret-project"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(repos_of(w.app.clone(), w.bob.clone()).await.is_empty());
}

async fn commit_file(app: &Router, token: &str, path: &str) {
    let put = Request::put("/v1/repos/alice/game/objects")
        .cred(&Cred::who(token))
        .body(Body::from("text"))
        .unwrap();
    let res = app.clone().oneshot(put).await.unwrap();
    let obj: Value =
        serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let req =
        json!({"path": path, "content": obj["content"], "base_revision": null, "message": "m"});
    let r = send(
        app,
        token,
        "POST",
        "/v1/repos/alice/game/checkin",
        Some(req),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
}

#[tokio::test]
async fn a_token_that_may_not_read_contents_cannot_tell_a_folder_from_a_missing_path() {
    let w = world().await;
    commit_file(&w.app, &w.alice, "Maps/big.umap/part.bin").await;
    commit_file(&w.app, &w.alice, "Source/dir/s.cpp").await;
    let r = create(
        &w.app,
        &w.alice,
        body("alice", "selected", &["alice/game"], &[("locks", "write")]),
    )
    .await;
    let locks_only = r.json::<api::CreatedToken>().token;
    let checkout = "/v1/repos/alice/game/checkout";
    let lfs = "/v1/repos/alice/game/info/lfs/locks";
    let ask = |who: String, uri: &'static str, path: &'static str| {
        let app = w.app.clone();
        async move { send(&app, &who, "POST", uri, Some(json!({"path": path}))).await }
    };

    let r = ask(w.alice.clone(), checkout, "Source/dir").await;
    assert!(r.is(StatusCode::BAD_REQUEST, "not_exclusive"));
    let r = ask(w.alice.clone(), checkout, "Maps/big.umap").await;
    assert!(r.is(StatusCode::BAD_REQUEST, "path_is_folder"));
    let r = ask(w.alice.clone(), lfs, "Source/dir").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    for (folder, missing) in [
        ("Source/dir", "Source/none"),
        ("Maps/big.umap", "Maps/none.umap"),
    ] {
        let (a, b) = (
            ask(locks_only.clone(), checkout, folder).await,
            ask(locks_only.clone(), checkout, missing).await,
        );
        assert_eq!(a.status, b.status, "{folder}");
        if a.status != StatusCode::OK {
            assert_eq!(
                a.json::<api::ErrorBody>().code,
                b.json::<api::ErrorBody>().code
            );
        }
    }
    let r = ask(locks_only.clone(), checkout, "Source/dir").await;
    assert!(r.is(StatusCode::BAD_REQUEST, "not_exclusive"));
    let r = ask(locks_only.clone(), checkout, "Maps/big.umap").await;
    assert_eq!(r.status, StatusCode::OK);
    let r = ask(locks_only.clone(), lfs, "Source/dir").await;
    assert_eq!(r.status, StatusCode::CREATED);
    let r = ask(locks_only.clone(), lfs, "Source/none").await;
    assert_eq!(r.status, StatusCode::CREATED);
}
