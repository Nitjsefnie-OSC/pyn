//! `GET /v1/me` and `GET /v1/account/deletion` per credential kind: a credential that is not full-scope never reads
//! the owner's hidden profile fields, visibility settings or `has_password`, nor the deletion status.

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
use serde_json::json;
use tower::ServiceExt;

const PASSWORD: &str = "correct horse battery";
const BIO: &str = "secret bio";

async fn server() -> (Router, std::sync::Arc<pyn_core::AccessService>) {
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
        Rules::empty(),
    ));
    let service = access.clone();
    let app = router(AppState {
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
    });
    (app, service)
}

struct Reply {
    status: StatusCode,
    set_cookie: Option<String>,
    body: Vec<u8>,
}

impl Reply {
    fn json<T: serde::de::DeserializeOwned>(&self) -> T {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&self.body)))
    }

    fn raw(&self) -> serde_json::Value {
        self.json()
    }

    fn code(&self) -> String {
        self.json::<api::ErrorBody>().code
    }
}

async fn call(
    app: &Router,
    cred: &Cred,
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
) -> Reply {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    b = b.cred(cred);
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let r = app
        .clone()
        .oneshot(b.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let (parts, body) = r.into_parts();
    Reply {
        status: parts.status,
        set_cookie: parts
            .headers
            .get("set-cookie")
            .map(|v| v.to_str().unwrap().to_string()),
        body: body.collect().await.unwrap().to_bytes().to_vec(),
    }
}

struct World {
    app: Router,
    session: Cred,
    full: Cred,
    scoped: Cred,
    read_only: Cred,
    service: Cred,
    access: std::sync::Arc<pyn_core::AccessService>,
}

async fn token(app: &Router, who: &Cred, perms: &[&str]) -> Cred {
    let body = cred::token_body("ci", ["alice/game"], perms);
    let r = call(app, who, "POST", "/v1/tokens", Some(body)).await;
    assert!(
        r.status.is_success(),
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    Cred::token(&r.json::<api::CreatedToken>().token)
}

/// alice has a hidden bio and a repository; each credential kind of hers (and a service credential) is minted.
async fn world() -> World {
    let (app, access) = server().await;
    let body = json!({"username": "alice", "password": PASSWORD});
    let r = call(
        &app,
        &Cred::SignedOut,
        "POST",
        "/v1/register",
        Some(body.clone()),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let r = call(
        &app,
        &Cred::SignedOut,
        "POST",
        "/v1/login",
        Some(body.clone()),
    )
    .await;
    let full = Cred::token(&r.json::<api::CreatedToken>().token);
    let r = call(&app, &Cred::SignedOut, "POST", "/v1/session", Some(body)).await;
    assert_eq!(r.status, StatusCode::OK);
    let cookie = r.set_cookie.clone().unwrap();
    let cookie = cookie.split(';').next().unwrap();
    let session = Cred::session_read(cookie.strip_prefix("pyn_session=").unwrap());

    let r = call(
        &app,
        &full,
        "PUT",
        "/v1/me/profile",
        Some(json!({"bio": BIO, "company": "Acme", "visibility": {"bio": false}})),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let r = call(
        &app,
        &full,
        "POST",
        "/v1/repos",
        Some(json!({"starter_policy": false, "owner": "alice", "name": "game"})),
    )
    .await;
    assert!(
        r.status.is_success(),
        "{}",
        String::from_utf8_lossy(&r.body)
    );

    let scoped = token(&app, &full, &["read", "lock", "checkin"]).await;
    let read_only = token(&app, &full, &["read"]).await;
    let r = call(
        &app,
        &Cred::dev("root"),
        "POST",
        "/v1/admin/service-credentials",
        Some(json!({"name": "billing", "scopes": ["manage_accounts"]})),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let service = Cred::service(&r.json::<api::CreatedServiceCredential>().secret);
    World {
        access,
        app,
        session,
        full,
        scoped,
        read_only,
        service,
    }
}

fn assert_full_view(r: &Reply, label: &str) {
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{label}: {}",
        String::from_utf8_lossy(&r.body)
    );
    let me: api::Account = r.json();
    assert_eq!(me.user, "alice", "{label}");
    assert_eq!(me.has_password, Some(true), "{label}");
    assert_eq!(me.profile.bio.as_deref(), Some(BIO), "{label}");
    assert_eq!(me.profile.company.as_deref(), Some("Acme"), "{label}");
    let v = me.profile.visibility.unwrap_or_else(|| panic!("{label}"));
    assert!(!v.bio, "{label}");
}

fn assert_reduced_view(r: &Reply, label: &str) {
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{label}: {}",
        String::from_utf8_lossy(&r.body)
    );
    let me: api::Account = r.json();
    assert_eq!(me.user, "alice", "{label}");
    assert!(!me.id.is_empty() && !me.admin, "{label}");
    assert_eq!(me.profile.bio, None, "{label}: hidden field");
    assert_eq!(
        me.profile.company.as_deref(),
        Some("Acme"),
        "{label}: public field"
    );
    assert_eq!(me.profile.visibility, None, "{label}");
    let raw = r.raw();
    assert!(raw.get("has_password").is_none(), "{label}: {raw}");
    assert!(raw["profile"].get("visibility").is_none(), "{label}: {raw}");
    assert!(!String::from_utf8_lossy(&r.body).contains(BIO), "{label}");
}

#[tokio::test]
async fn me_gives_a_full_scope_credential_the_full_own_view() {
    let w = world().await;
    for (label, cred) in [("session", &w.session), ("full token", &w.full)] {
        assert_full_view(&call(&w.app, cred, "GET", "/v1/me", None).await, label);
    }
    let dev = call(&w.app, &Cred::dev("root"), "GET", "/v1/me", None).await;
    let me: api::Account = dev.json();
    assert_eq!((me.user.as_str(), me.admin), ("root", true));
    assert_eq!(me.has_password, Some(false));
    assert!(me.profile.visibility.is_some());
}

#[tokio::test]
async fn me_gives_a_narrower_token_only_the_public_view() {
    let w = world().await;
    for (label, cred) in [("scoped", &w.scoped), ("read-only", &w.read_only)] {
        assert_reduced_view(&call(&w.app, cred, "GET", "/v1/me", None).await, label);
    }
}

#[tokio::test]
async fn me_refuses_signed_out_and_service_credentials() {
    let w = world().await;
    let r = call(&w.app, &Cred::SignedOut, "GET", "/v1/me", None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let r = call(&w.app, &w.service, "GET", "/v1/me", None).await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    assert_eq!(r.code(), "service_credential_not_allowed");
}

#[tokio::test]
async fn deletion_status_needs_a_full_scope_credential() {
    let w = world().await;
    for (label, cred) in [("session", &w.session), ("full token", &w.full)] {
        let r = call(&w.app, cred, "GET", "/v1/account/deletion", None).await;
        assert_eq!(r.status, StatusCode::OK, "{label}");
        let s: api::AccountDeletionStatus = r.json();
        assert_eq!((s.user.as_str(), s.pending), ("alice", false), "{label}");
    }
    let r = call(
        &w.app,
        &Cred::dev("alice"),
        "GET",
        "/v1/account/deletion",
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json::<api::AccountDeletionStatus>().user, "alice");

    let r = call(
        &w.app,
        &Cred::SignedOut,
        "GET",
        "/v1/account/deletion",
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let r = call(&w.app, &w.service, "GET", "/v1/account/deletion", None).await;
    assert_eq!(r.code(), "service_credential_not_allowed");
    for (label, cred) in [("scoped", &w.scoped), ("read-only", &w.read_only)] {
        let r = call(&w.app, cred, "GET", "/v1/account/deletion", None).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{label}");
        assert_eq!(r.code(), "forbidden", "{label}");
        let r = call(&w.app, cred, "POST", "/v1/account/deletion/restore", None).await;
        assert_eq!(r.code(), "forbidden", "{label}: restore agrees");
    }
}

#[tokio::test]
async fn a_pending_accounts_own_session_still_reads_the_status() {
    let w = world().await;
    let body = json!({"username": "carol", "password": PASSWORD});
    call(
        &w.app,
        &Cred::SignedOut,
        "POST",
        "/v1/register",
        Some(body.clone()),
    )
    .await;
    let r = call(
        &w.app,
        &Cred::SignedOut,
        "POST",
        "/v1/login",
        Some(body.clone()),
    )
    .await;
    let token = Cred::token(&r.json::<api::CreatedToken>().token);
    let r = call(&w.app, &Cred::SignedOut, "POST", "/v1/session", Some(body)).await;
    let set = r.set_cookie.unwrap();
    let cookie = set.split(';').next().unwrap().strip_prefix("pyn_session=");
    let session = Cred::session_read(cookie.unwrap());

    let schedule = json!({"password": PASSWORD});
    let r = call(
        &w.app,
        &token,
        "POST",
        "/v1/account/deletion",
        Some(schedule),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    for (label, cred) in [("session", &session), ("token", &token)] {
        let r = call(&w.app, cred, "GET", "/v1/account/deletion", None).await;
        assert_eq!(r.status, StatusCode::OK, "{label}");
        let s: api::AccountDeletionStatus = r.json();
        assert_eq!((s.user.as_str(), s.pending), ("carol", true), "{label}");
        let r = call(&w.app, cred, "GET", "/v1/me", None).await;
        assert_eq!(r.code(), "account_pending_deletion", "{label}");
    }
}

#[tokio::test]
async fn me_says_what_made_the_call_and_whether_it_is_full_scope() {
    use api::CredentialKind::{Development, Session, Token};
    let w = world().await;
    let dev = Cred::dev("alice");
    for (cred, kind, full_scope) in [
        (&w.session, Session, true),
        (&w.full, Token, true),
        (&w.scoped, Token, false),
        (&w.read_only, Token, false),
        (&dev, Development, true),
    ] {
        let r = call(&w.app, cred, "GET", "/v1/me", None).await;
        let said = r.json::<api::Account>().credential;
        assert_eq!(
            said,
            Some(api::CallingCredential {
                kind,
                full_scope,
                agent: None
            }),
            "{}",
            r.raw()
        );
    }

    let (cookie, csrf) = w
        .access
        .session_for_tests(&UserId::new("root"))
        .await
        .unwrap();
    let admin = Cred::session(&cookie, &csrf);
    let (acting, _) = cred::start_acting(&w.app, &admin, "alice").await;
    let r = call(&w.app, &acting, "GET", "/v1/me", None).await;
    assert_eq!(r.raw()["credential"]["kind"], "access_session");
    assert_eq!(r.raw()["credential"]["full_scope"], false);
}

/// A new web session of alice as a credential that may write.
async fn web_session(app: &Router) -> Cred {
    let body = json!({"username": "alice", "password": PASSWORD});
    let r = call(app, &Cred::SignedOut, "POST", "/v1/session", Some(body)).await;
    let csrf = r.json::<api::SessionInfo>().csrf_token;
    let set = r.set_cookie.unwrap();
    let cookie = set.split(';').next().unwrap().strip_prefix("pyn_session=");
    Cred::session(cookie.unwrap(), &csrf)
}

#[tokio::test]
async fn sessions_are_listed_and_ended_one_or_all_by_a_full_scope_credential() {
    let w = world().await;
    let mine = web_session(&w.app).await;
    let list = async |cred: &Cred| {
        let r = call(&w.app, cred, "GET", "/v1/me/sessions", None).await;
        assert_eq!(r.status, StatusCode::OK);
        r.json::<Vec<api::WebSession>>()
    };
    let status = async |cred: &Cred| call(&w.app, cred, "GET", "/v1/session", None).await.status;

    let seen = list(&mine).await;
    assert_eq!(seen.len(), 2);
    assert_eq!(seen.iter().filter(|s| s.current).count(), 1);
    assert!(list(&w.full).await.iter().all(|s| !s.current));
    for cred in [&w.scoped, &w.read_only] {
        let r = call(&w.app, cred, "GET", "/v1/me/sessions", None).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
        let r = call(&w.app, cred, "DELETE", "/v1/me/sessions", None).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
    }

    let other = seen.iter().find(|s| !s.current).unwrap();
    let uri = format!("/v1/me/sessions/{}", other.id);
    let r = call(&w.app, &mine, "DELETE", &uri, None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_eq!(r.set_cookie, None, "another session keeps the cookie");
    assert_eq!(status(&w.session).await, StatusCode::UNAUTHORIZED);
    let r = call(&w.app, &mine, "DELETE", &uri, None).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::NOT_FOUND, "session_not_found")
    );

    let second = web_session(&w.app).await;
    let r = call(&w.app, &mine, "DELETE", "/v1/me/sessions", None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert!(r.set_cookie.unwrap().contains("Max-Age=0"));
    for cred in [&mine, &second] {
        assert_eq!(status(cred).await, StatusCode::UNAUTHORIZED);
    }
    assert!(list(&w.full).await.is_empty(), "the sign-in token stays");
}

#[tokio::test]
async fn an_optional_session_read_answers_null_where_the_plain_one_is_refused() {
    let w = world().await;
    let read = async |cred: &Cred, query: &str| {
        let uri = format!("/v1/session{query}");
        let r = call(&w.app, cred, "GET", &uri, None).await;
        (r.status, r.json::<serde_json::Value>())
    };
    let ended = web_session(&w.app).await;
    let r = call(&w.app, &ended, "DELETE", "/v1/session", None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);

    for cred in [&Cred::SignedOut, &ended, &w.full] {
        assert_eq!(
            read(cred, "?optional=true").await,
            (StatusCode::OK, serde_json::Value::Null)
        );
        for query in ["", "?optional=false"] {
            let (status, body) = read(cred, query).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{query}");
            assert_eq!(body["code"], "unauthenticated", "{query}");
        }
    }
    let plain = read(&w.session, "").await;
    assert_eq!(plain.0, StatusCode::OK);
    assert!(plain.1["csrf_token"].is_string());
    assert_eq!(read(&w.session, "?optional=true").await, plain);
}
