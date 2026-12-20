//! The HTTP contract of per-owner limits and usage: opt-in, distinct error codes, admin and service access.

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
    AccessConfig, AccessService, AuthProvider, Limits, RegistrationMode, Repositories, Rules,
    SystemClock, UserId,
};
use pyn_proto as api;
use pyn_server::auth::{BearerAuth, DevHeaderAuth};
use pyn_server::{AppState, router};
use serde_json::json;
use tower::ServiceExt;

const PASSWORD: &str = "correct horse battery";

async fn server(default_limits: Limits) -> Router {
    server_with_cap(default_limits, None).await
}

async fn server_with_cap(default_limits: Limits, upload_cap: Option<u64>) -> Router {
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
            default_limits,
            ..AccessConfig::default()
        })
        .with_registry(meta.clone())
        .with_audit(audit.clone()),
    );
    access.admin_for_tests(&UserId::new("root")).await.unwrap();
    let mut repos = Repositories::new(
        meta,
        objects.clone(),
        audit,
        access.clone(),
        clock,
        Rules::from_toml("[meta]\ndefault = \"shared\"\n").unwrap(),
    );
    if let Some(bytes) = upload_cap {
        repos = repos.with_unreferenced_upload_cap(bytes);
    }
    let repos = Arc::new(repos);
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

/// `who` is a dev-header user name, or a bearer secret (`pyn_...` token or `pyns_...` service credential).
async fn send(
    app: &Router,
    who: &str,
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
) -> Reply {
    let builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    let builder = builder.cred(&Cred::who(who));
    let req = builder
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap();
    let r = app.clone().oneshot(req).await.unwrap();
    Reply {
        status: r.status(),
        body: r.into_body().collect().await.unwrap().to_bytes().to_vec(),
    }
}

async fn put_object(app: &Router, who: &str, repo: &str, bytes: &str) -> String {
    let req = Request::builder()
        .method("PUT")
        .uri(format!("/v1/repos/{repo}/objects"))
        .cred(&Cred::bearer(who))
        .body(Body::from(bytes.to_string()))
        .unwrap();
    let r = app.clone().oneshot(req).await.unwrap();
    let body = r.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice::<api::PutObjectResponse>(&body)
        .unwrap()
        .content
}

/// Signs `name` up and returns a bearer token without admin rights.
async fn token_for(app: &Router, name: &str) -> String {
    let body = json!({"username": name, "password": PASSWORD});
    let r = send(app, "root", "POST", "/v1/register", Some(body.clone())).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let r = send(app, "root", "POST", "/v1/login", Some(body)).await;
    r.json::<api::CreatedToken>().token
}

async fn service(app: &Router, name: &str, scopes: &[&str]) -> String {
    let r = send(
        app,
        "root",
        "POST",
        "/v1/admin/service-credentials",
        Some(json!({"name": name, "scopes": scopes})),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);
    r.json::<api::CreatedServiceCredential>().secret
}

async fn make_repo(app: &Router, who: &str, name: &str) -> Reply {
    send(
        app,
        who,
        "POST",
        "/v1/repos",
        Some(json!({"starter_policy": false, "name": name})),
    )
    .await
}

#[tokio::test]
async fn a_server_with_no_limits_set_reports_everything_unlimited_and_enforces_nothing() {
    let app = server(Limits::default()).await;
    let alice = token_for(&app, "alice").await;
    for i in 0..8 {
        assert_eq!(
            make_repo(&app, &alice, &format!("r{i}")).await.status,
            StatusCode::CREATED
        );
    }
    let r = send(&app, &alice, "GET", "/v1/owners/alice/limits", None).await;
    let limits = r.json::<api::OwnerLimits>();
    assert_eq!(limits.kind, api::OwnerKind::User);
    assert_eq!(limits.effective, api::Limits::default());
    assert_eq!(limits.own, api::Limits::default());

    let r = send(&app, &alice, "GET", "/v1/owners/alice/usage", None).await;
    let usage = r.json::<api::OwnerUsage>();
    assert_eq!(
        (
            usage.usage.repositories,
            usage.usage.members,
            usage.usage.stored_bytes
        ),
        (8, None, 0)
    );
    assert_eq!(usage.repositories.len(), 8);

    let r = send(&app, "root", "GET", "/v1/admin/limits", None).await;
    let listing = r.json::<api::LimitsListing>();
    assert_eq!(listing.defaults, api::Limits::default());
    assert!(listing.owners.is_empty());
}

#[tokio::test]
async fn the_repository_limit_is_set_by_an_administrator_and_refused_with_its_own_code() {
    let app = server(Limits::default()).await;
    let alice = token_for(&app, "alice").await;
    let r = send(
        &app,
        "root",
        "PATCH",
        "/v1/admin/owners/alice/limits",
        Some(json!({"repositories": 1})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json::<api::OwnerLimits>().effective.repositories, Some(1));

    assert_eq!(
        make_repo(&app, &alice, "one").await.status,
        StatusCode::CREATED
    );
    let r = make_repo(&app, &alice, "two").await;
    assert!(
        r.is(StatusCode::CONFLICT, "repo_limit_reached"),
        "{:?}",
        String::from_utf8_lossy(&r.body)
    );

    let shown = send(&app, &alice, "GET", "/v1/owners/alice/limits", None).await;
    assert_eq!(shown.json::<api::OwnerLimits>().own.repositories, Some(1));

    let r = send(
        &app,
        "root",
        "PATCH",
        "/v1/admin/owners/alice/limits",
        Some(json!({"repositories": null})),
    )
    .await;
    assert_eq!(
        r.json::<api::OwnerLimits>().effective,
        api::Limits::default()
    );
    assert_eq!(
        make_repo(&app, &alice, "two").await.status,
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn an_absent_field_is_untouched_and_bad_values_are_refused() {
    let app = server(Limits::default()).await;
    token_for(&app, "alice").await;
    send(
        &app,
        "root",
        "PATCH",
        "/v1/admin/owners/alice/limits",
        Some(json!({"repositories": 3, "storage_bytes": 500})),
    )
    .await;
    let r = send(
        &app,
        "root",
        "PATCH",
        "/v1/admin/owners/alice/limits",
        Some(json!({"storage_bytes": null})),
    )
    .await;
    let own = r.json::<api::OwnerLimits>().own;
    assert_eq!((own.repositories, own.storage_bytes), (Some(3), None));

    for body in [
        json!({"repositories": -1}),
        json!({"repositories": 18446744073709551615u64}),
        json!({"members": 2}),
    ] {
        let r = send(
            &app,
            "root",
            "PATCH",
            "/v1/admin/owners/alice/limits",
            Some(body.clone()),
        )
        .await;
        assert!(r.status.is_client_error(), "{body}: {}", r.status);
    }
    let r = send(
        &app,
        "root",
        "PATCH",
        "/v1/admin/owners/ghost/limits",
        Some(json!({"repositories": 1})),
    )
    .await;
    assert!(r.is(StatusCode::NOT_FOUND, "user_not_found"));
}

#[tokio::test]
async fn storage_and_member_limits_have_their_own_codes() {
    let app = server(Limits::default()).await;
    let alice = token_for(&app, "alice").await;
    let bob = token_for(&app, "bob").await;
    let carol = token_for(&app, "carol").await;
    make_repo(&app, &alice, "game").await;
    send(
        &app,
        "root",
        "PATCH",
        "/v1/admin/owners/alice/limits",
        Some(json!({"storage_bytes": 8})),
    )
    .await;

    let small = put_object(&app, &alice, "alice/game", "12345").await;
    let checkin = |path: &str, content: &str| json!({"path": path, "content": content, "base_revision": null, "message": "m"});
    let r = send(
        &app,
        &alice,
        "POST",
        "/v1/repos/alice/game/checkin",
        Some(checkin("a", &small)),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let more = put_object(&app, &alice, "alice/game", "67890").await;
    let r = send(
        &app,
        &alice,
        "POST",
        "/v1/repos/alice/game/checkin",
        Some(checkin("b", &more)),
    )
    .await;
    assert!(
        r.is(StatusCode::CONFLICT, "storage_limit_reached"),
        "{:?}",
        String::from_utf8_lossy(&r.body)
    );

    let r = send(&app, &alice, "GET", "/v1/repos/alice/game/usage", None).await;
    let used = r.json::<api::RepoUsage>();
    assert_eq!(
        (
            used.repository.as_str(),
            used.stored_bytes,
            used.files,
            used.revisions
        ),
        ("alice/game", 5, 1, 1)
    );

    send(
        &app,
        &alice,
        "POST",
        "/v1/orgs",
        Some(json!({"name": "acme"})),
    )
    .await;
    send(
        &app,
        "root",
        "PATCH",
        "/v1/admin/owners/acme/limits",
        Some(json!({"members": 2})),
    )
    .await;
    let r = send(
        &app,
        &alice,
        "POST",
        "/v1/orgs/acme/members",
        Some(json!({"user": "bob", "role": "member"})),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::ACCEPTED,
        "{:?}",
        String::from_utf8_lossy(&r.body)
    );
    let r = send(&app, &bob, "POST", "/v1/me/invitations/acme/accept", None).await;
    assert_eq!(r.status, StatusCode::OK);
    let invite = Some(json!({"user": "carol", "role": "member"}));
    let r = send(
        &app,
        &alice,
        "POST",
        "/v1/orgs/acme/members",
        invite.clone(),
    )
    .await;
    assert!(r.is(StatusCode::CONFLICT, "member_limit_reached"));
    let grant = Some(json!({"grant": {"organization": "acme", "role": "member"}}));
    let r = send(&app, "root", "POST", "/v1/admin/invitations", grant).await;
    assert!(r.is(StatusCode::CONFLICT, "member_limit_reached"));
    let limits = "/v1/admin/owners/acme/limits";
    send(&app, "root", "PATCH", limits, Some(json!({"members": 3}))).await;
    let r = send(&app, &alice, "POST", "/v1/orgs/acme/members", invite).await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    send(&app, "root", "PATCH", limits, Some(json!({"members": 2}))).await;
    let r = send(&app, &carol, "POST", "/v1/me/invitations/acme/accept", None).await;
    assert!(r.is(StatusCode::CONFLICT, "member_limit_reached"));
    let r = send(&app, &alice, "GET", "/v1/owners/acme/usage", None).await;
    assert_eq!(r.json::<api::OwnerUsage>().usage.members, Some(2));
}

#[tokio::test]
async fn a_configured_unreferenced_upload_cap_refuses_uploads_past_it() {
    let app = server_with_cap(Limits::default(), Some(8)).await;
    let alice = token_for(&app, "alice").await;
    make_repo(&app, &alice, "game").await;
    put_object(&app, &alice, "alice/game", "12345").await;
    let req = Request::builder()
        .method("PUT")
        .uri("/v1/repos/alice/game/objects")
        .cred(&Cred::bearer(&alice))
        .body(Body::from("67890"))
        .unwrap();
    let r = app.clone().oneshot(req).await.unwrap();
    assert_eq!(r.status(), StatusCode::CONFLICT);
    let body = r.into_body().collect().await.unwrap().to_bytes();
    assert!(String::from_utf8_lossy(&body).contains("storage_limit_reached"));
}

#[tokio::test]
async fn the_owned_organization_limit_is_set_enforced_and_shown() {
    let app = server(Limits::default()).await;
    let alice = token_for(&app, "alice").await;
    let create = |name: &'static str| json!({ "name": name });
    let r = send(
        &app,
        "root",
        "PATCH",
        "/v1/admin/owners/alice/limits",
        Some(json!({"owned_orgs": 1})),
    )
    .await;
    assert_eq!(r.json::<api::OwnerLimits>().own.owned_orgs, Some(1));
    let r = send(&app, &alice, "POST", "/v1/orgs", Some(create("one"))).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let r = send(&app, &alice, "POST", "/v1/orgs", Some(create("two"))).await;
    assert!(r.is(StatusCode::CONFLICT, "owned_org_limit_reached"));
    let r = send(&app, &alice, "GET", "/v1/owners/alice/usage", None).await;
    let report = r.json::<api::OwnerUsage>();
    assert_eq!(report.usage.owned_orgs, Some(1));
    assert_eq!(report.limits.effective.owned_orgs, Some(1));
    let r = send(
        &app,
        "root",
        "PATCH",
        "/v1/admin/owners/one/limits",
        Some(json!({"owned_orgs": 1})),
    )
    .await;
    assert!(r.is(StatusCode::BAD_REQUEST, "invalid_request"));
    let r = send(
        &app,
        "root",
        "PATCH",
        "/v1/admin/owners/alice/limits",
        Some(json!({"owned_orgs": null})),
    )
    .await;
    assert_eq!(r.json::<api::OwnerLimits>().own.owned_orgs, None);
    let r = send(&app, &alice, "POST", "/v1/orgs", Some(create("two"))).await;
    assert_eq!(r.status, StatusCode::CREATED);
}

#[tokio::test]
async fn the_server_default_shows_in_every_owners_effective_limits() {
    let app = server(Limits {
        repositories: Some(2),
        members: Some(10),
        owned_orgs: Some(3),
        storage_bytes: None,
    })
    .await;
    let alice = token_for(&app, "alice").await;
    let r = send(&app, &alice, "GET", "/v1/owners/alice/limits", None).await;
    let limits = r.json::<api::OwnerLimits>();
    assert_eq!(limits.effective.repositories, Some(2));
    assert_eq!(limits.effective.members, None, "a user has no member limit");
    assert_eq!(limits.effective.owned_orgs, Some(3));
    assert_eq!(limits.own, api::Limits::default());
    let r = send(&app, "root", "GET", "/v1/admin/limits", None).await;
    assert_eq!(r.json::<api::LimitsListing>().defaults.members, Some(10));
}

#[tokio::test]
async fn only_the_right_callers_may_set_or_read_limits() {
    let app = server(Limits::default()).await;
    let alice = token_for(&app, "alice").await;
    let bob = token_for(&app, "bob").await;
    let patch = Some(json!({"repositories": 1}));

    let r = send(
        &app,
        &alice,
        "PATCH",
        "/v1/admin/owners/alice/limits",
        patch.clone(),
    )
    .await;
    assert!(
        r.is(StatusCode::FORBIDDEN, "server_admin_required"),
        "an owner cannot raise their own limit"
    );
    let r = send(&app, &alice, "GET", "/v1/admin/limits", None).await;
    assert!(r.is(StatusCode::FORBIDDEN, "server_admin_required"));
    let r = send(&app, &bob, "GET", "/v1/owners/alice/limits", None).await;
    assert!(r.is(StatusCode::FORBIDDEN, "not_namespace_owner"));
    let r = send(&app, &bob, "GET", "/v1/owners/alice/usage", None).await;
    assert!(r.is(StatusCode::FORBIDDEN, "not_namespace_owner"));

    let narrow = service(&app, "accounts", &["manage_accounts"]).await;
    let r = send(
        &app,
        &narrow,
        "PATCH",
        "/v1/admin/owners/alice/limits",
        patch.clone(),
    )
    .await;
    assert!(r.is(StatusCode::FORBIDDEN, "service_scope_required"));
    let r = send(&app, &narrow, "GET", "/v1/owners/alice/usage", None).await;
    assert!(r.is(StatusCode::FORBIDDEN, "service_scope_required"));

    let billing = service(&app, "billing", &["manage_limits"]).await;
    let r = send(
        &app,
        &billing,
        "PATCH",
        "/v1/admin/owners/alice/limits",
        patch,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let r = send(&app, &billing, "GET", "/v1/owners/alice/usage", None).await;
    assert_eq!(r.status, StatusCode::OK);
    let r = send(&app, &billing, "GET", "/v1/admin/limits", None).await;
    assert_eq!(r.json::<api::LimitsListing>().owners.len(), 1);
    let r = send(&app, &billing, "GET", "/v1/repos", None).await;
    assert!(r.is(StatusCode::FORBIDDEN, "service_credential_not_allowed"));
}

#[tokio::test]
async fn limit_changes_reach_the_server_audit_log() {
    let app = server(Limits::default()).await;
    token_for(&app, "alice").await;
    send(
        &app,
        "root",
        "PATCH",
        "/v1/admin/owners/alice/limits",
        Some(json!({"repositories": 4})),
    )
    .await;
    let r = send(&app, "root", "GET", "/v1/admin/audit", None).await;
    let page = r.json::<api::AuditPage>();
    let entry = page
        .entries
        .iter()
        .find(|e| e.action == "owner_limits_changed")
        .expect("an audit entry");
    assert_eq!(
        entry.detail,
        "alice: repositories 4, members default, owned organizations default, storage bytes default"
    );
}

#[tokio::test]
async fn ids_are_exposed_consistently_and_never_reused() {
    let app = server(Limits::default()).await;
    let alice = token_for(&app, "alice").await;

    let me = send(&app, &alice, "GET", "/v1/me", None)
        .await
        .json::<api::Account>();
    let created = make_repo(&app, &alice, "game")
        .await
        .json::<api::RepoInfo>();
    assert_eq!(created.owner_id, me.id);
    assert!(created.id.starts_with('r'));

    let repo_me = send(&app, &alice, "GET", "/v1/repos/alice/game/me", None).await;
    assert_eq!(repo_me.json::<api::Me>().user_id, me.id);

    let limits = send(&app, &alice, "GET", "/v1/owners/alice/limits", None).await;
    assert_eq!(limits.json::<api::OwnerLimits>().owner_id, me.id);
    let usage = send(&app, &alice, "GET", "/v1/owners/alice/usage", None)
        .await
        .json::<api::OwnerUsage>();
    assert_eq!(usage.owner_id, me.id);
    assert_eq!(usage.limits.owner_id, me.id);
    assert_eq!(usage.repositories[0].repo_id, created.id);
    let one = send(&app, &alice, "GET", "/v1/repos/alice/game/usage", None).await;
    assert_eq!(one.json::<api::RepoUsage>().repo_id, created.id);

    let listed = send(&app, &alice, "GET", "/v1/repos", None).await;
    assert_eq!(listed.json::<api::RepoPage>().repos[0].id, created.id);

    let renamed = send(
        &app,
        &alice,
        "PATCH",
        "/v1/repos/alice/game",
        Some(json!({"name": "game2"})),
    )
    .await
    .json::<api::RepoInfo>();
    assert_eq!(
        (renamed.id.as_str(), renamed.name.as_str()),
        (created.id.as_str(), "game2")
    );
    let gone = send(&app, &alice, "DELETE", "/v1/repos/alice/game2", None).await;
    assert_eq!(gone.status, StatusCode::NO_CONTENT);
    let again = make_repo(&app, &alice, "game2")
        .await
        .json::<api::RepoInfo>();
    assert_ne!(again.id, created.id);

    let org = send(
        &app,
        &alice,
        "POST",
        "/v1/orgs",
        Some(json!({"name": "acme"})),
    )
    .await
    .json::<api::OrgInfo>();
    assert!(org.id.starts_with('o'));
    let org_limits = send(&app, "root", "GET", "/v1/owners/acme/limits", None).await;
    assert_eq!(org_limits.json::<api::OwnerLimits>().owner_id, org.id);
    let listing = send(&app, "root", "GET", "/v1/admin/users", None).await;
    let accounts = listing.json::<Vec<api::AccountInfo>>();
    assert_eq!(
        accounts.iter().find(|a| a.user == "alice").unwrap().id,
        me.id
    );
    let gone = send(&app, &alice, "DELETE", "/v1/orgs/acme", None).await;
    assert_eq!(gone.status, StatusCode::NO_CONTENT);
    let org2 = send(
        &app,
        &alice,
        "POST",
        "/v1/orgs",
        Some(json!({"name": "acme"})),
    )
    .await
    .json::<api::OrgInfo>();
    assert_ne!(org2.id, org.id);
}

/// A token made by `session`, limited to `repos`, read only.
async fn made_token(app: &Router, session: &str, repos: &[&str]) -> String {
    let r = send(
        app,
        session,
        "POST",
        "/v1/tokens",
        Some(cred::token_body("t", repos, ["read"])),
    )
    .await;
    assert!(
        r.status.is_success(),
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    r.json::<api::CreatedToken>().token
}

#[tokio::test]
async fn owner_usage_and_limits_need_a_full_scope_credential() {
    let app = server(Limits::default()).await;
    let alice = token_for(&app, "alice").await;
    let bob = token_for(&app, "bob").await;
    for name in ["game", "vault"] {
        assert_eq!(
            make_repo(&app, &alice, name).await.status,
            StatusCode::CREATED
        );
    }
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
    let r = send(
        &app,
        &alice,
        "POST",
        "/v1/repos",
        Some(json!({"starter_policy": false, "owner": "acme", "name": "plans", "visibility": "private"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);

    let scoped = made_token(&app, &alice, &["alice/game"]).await;
    let org_scoped = made_token(&app, &alice, &["acme/plans"]).await;
    let billing = service(&app, "billing", &["manage_limits"]).await;
    let accounts = service(&app, "accounts", &["manage_accounts"]).await;

    for route in ["usage", "limits"] {
        let uri = |owner: &str| format!("/v1/owners/{owner}/{route}");
        let r = send(&app, "", "GET", &uri("alice"), None).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{route}");
        for (who, name) in [(&alice, "full-scope token"), (&billing, "service")] {
            let r = send(&app, who, "GET", &uri("alice"), None).await;
            assert_eq!(r.status, StatusCode::OK, "{route} {name}");
        }
        let r = send(&app, &alice, "GET", &uri("acme"), None).await;
        assert_eq!(r.status, StatusCode::OK, "{route} org owner full token");
        for dev in ["root", "alice"] {
            let r = send(&app, dev, "GET", &uri("alice"), None).await;
            assert_eq!(r.status, StatusCode::OK, "{route} dev {dev}");
        }
        for (who, owner, name) in [
            (&scoped, "alice", "scoped token of the owner"),
            (&org_scoped, "acme", "scoped token of an org owner"),
            (&scoped, "nobody", "scoped token, missing owner"),
        ] {
            let r = send(&app, who, "GET", &uri(owner), None).await;
            assert!(r.is(StatusCode::FORBIDDEN, "forbidden"), "{route} {name}");
            let text = String::from_utf8_lossy(&r.body);
            assert!(!text.contains("vault") && !text.contains("plans"), "{text}");
        }
        let r = send(&app, &accounts, "GET", &uri("alice"), None).await;
        assert!(
            r.is(StatusCode::FORBIDDEN, "service_scope_required"),
            "{route}"
        );
    }
    let r = send(&app, &alice, "GET", "/v1/owners/alice/usage", None).await;
    let names: Vec<_> = r
        .json::<api::OwnerUsage>()
        .repositories
        .into_iter()
        .map(|u| u.repository)
        .collect();
    assert_eq!(names, ["alice/game", "alice/vault"]);
}

#[tokio::test]
async fn resource_owners_are_managed_through_the_admin_routes_only() {
    let app = server(Limits::default()).await;
    let alice = token_for(&app, "alice").await;
    let create = Some(json!({"name": "studio"}));
    let r = send(
        &app,
        &alice,
        "POST",
        "/v1/admin/resource-owners",
        create.clone(),
    )
    .await;
    assert!(r.is(StatusCode::FORBIDDEN, "server_admin_required"));
    let r = send(
        &app,
        "root",
        "POST",
        "/v1/admin/resource-owners",
        create.clone(),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);
    assert_eq!(r.json::<api::ResourceOwner>().name, "studio");
    let r = send(&app, "root", "POST", "/v1/admin/resource-owners", create).await;
    assert!(r.is(StatusCode::CONFLICT, "resource_owner_exists"));
    let r = send(&app, &alice, "GET", "/v1/admin/resource-owners", None).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = send(&app, "root", "GET", "/v1/admin/resource-owners/ghost", None).await;
    assert!(r.is(StatusCode::NOT_FOUND, "resource_owner_not_found"));
    let r = send(
        &app,
        "root",
        "PATCH",
        "/v1/admin/resource-owners/studio/limits",
        Some(json!({"storage_bytes": -1})),
    )
    .await;
    assert!(r.status.is_client_error());
}

#[tokio::test]
async fn members_share_a_storage_limit_and_every_read_says_which_group_applies() {
    let app = server(Limits::default()).await;
    let alice = token_for(&app, "alice").await;
    let bob = token_for(&app, "bob").await;
    make_repo(&app, &alice, "game").await;
    make_repo(&app, &bob, "game").await;
    send(
        &app,
        "root",
        "POST",
        "/v1/admin/resource-owners",
        Some(json!({"name": "studio"})),
    )
    .await;
    for owner in ["alice", "bob"] {
        let uri = format!("/v1/admin/resource-owners/studio/members/{owner}");
        let r = send(&app, "root", "PUT", &uri, None).await;
        assert_eq!(
            r.status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&r.body)
        );
    }
    let r = send(
        &app,
        "root",
        "PATCH",
        "/v1/admin/resource-owners/studio/limits",
        Some(json!({"storage_bytes": 8})),
    )
    .await;
    assert_eq!(r.json::<api::ResourceOwner>().storage_bytes, Some(8));

    let checkin = |path: &str, content: &str| json!({"path": path, "content": content, "base_revision": null, "message": "m"});
    let first = put_object(&app, &alice, "alice/game", "12345").await;
    let r = send(
        &app,
        &alice,
        "POST",
        "/v1/repos/alice/game/checkin",
        Some(checkin("a", &first)),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let second = put_object(&app, &bob, "bob/game", "67890").await;
    let r = send(
        &app,
        &bob,
        "POST",
        "/v1/repos/bob/game/checkin",
        Some(checkin("b", &second)),
    )
    .await;
    assert!(r.is(StatusCode::CONFLICT, "storage_limit_reached"));
    assert!(
        r.json::<api::ErrorBody>()
            .message
            .contains("resource owner studio"),
        "{}",
        String::from_utf8_lossy(&r.body)
    );

    let r = send(&app, &bob, "GET", "/v1/owners/bob/limits", None).await;
    let group = r.json::<api::OwnerLimits>().resource_owner.unwrap();
    assert_eq!(
        (group.name.as_str(), group.storage_bytes),
        ("studio", Some(8))
    );
    let r = send(&app, &bob, "GET", "/v1/owners/bob/usage", None).await;
    let usage = r.json::<api::OwnerUsage>();
    assert_eq!(usage.usage.stored_bytes, 0);
    assert_eq!(usage.resource_owner_usage.unwrap().stored_bytes, 5);

    let r = send(
        &app,
        "root",
        "GET",
        "/v1/admin/resource-owners/studio/usage",
        None,
    )
    .await;
    let report = r.json::<api::ResourceOwnerUsage>();
    assert_eq!(report.usage.stored_bytes, 5);
    let each: Vec<_> = report
        .members
        .iter()
        .map(|m| (m.owner.as_str(), m.usage.stored_bytes))
        .collect();
    assert_eq!(each, [("alice", 5), ("bob", 0)]);

    let r = send(
        &app,
        "root",
        "DELETE",
        "/v1/admin/resource-owners/studio",
        None,
    )
    .await;
    assert!(r.is(StatusCode::CONFLICT, "resource_owner_not_empty"));
    for owner in ["alice", "bob"] {
        let uri = format!("/v1/admin/resource-owners/studio/members/{owner}");
        assert_eq!(
            send(&app, "root", "DELETE", &uri, None).await.status,
            StatusCode::NO_CONTENT
        );
    }
    let r = send(
        &app,
        "root",
        "DELETE",
        "/v1/admin/resource-owners/studio",
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let r = send(
        &app,
        &bob,
        "POST",
        "/v1/repos/bob/game/checkin",
        Some(checkin("b", &second)),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "out of the group, no limit");
}
