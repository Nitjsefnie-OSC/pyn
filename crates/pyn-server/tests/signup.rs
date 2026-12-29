//! The HTTP contract of open-registration protection: verification, approval, rate limits, account administration.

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
    AccessConfig, AccessMode, AccessService, AuthProvider, MemoryEmailSender, RateLimits,
    RegistrationMode, Repositories, Rules, SystemClock,
};
use pyn_proto as api;
use pyn_server::auth::{BearerAuth, DevHeaderAuth};
use pyn_server::{AppState, router};
use tower::ServiceExt;

const PASSWORD: &str = "correct horse battery";

struct Server {
    app: Router,
    mail: Arc<MemoryEmailSender>,
}

fn server_with(trust_forwarded: bool, config: impl FnOnce(&mut AccessConfig)) -> Server {
    server_using(trust_forwarded, config, |mail| mail)
}

fn server_using(
    trust_forwarded: bool,
    config: impl FnOnce(&mut AccessConfig),
    wrap: impl FnOnce(Arc<MemoryEmailSender>) -> Arc<dyn pyn_core::EmailSender>,
) -> Server {
    let clock = Arc::new(SystemClock);
    let objects = Arc::new(MemoryObjectStore::new());
    let audit = Arc::new(MemoryAuditStore::new());
    let mail = Arc::new(MemoryEmailSender::new());
    let mut cfg = AccessConfig {
        registration: RegistrationMode::Open,
        public_url: "https://pyn.example".into(),
        ..AccessConfig::default()
    };
    config(&mut cfg);
    let access = Arc::new(
        AccessService::new(
            Arc::new(MemoryAccessStore::new()),
            clock.clone(),
            Arc::new(pyn_core::MemoryLimitEvents::new()),
        )
        .with_config(cfg)
        .with_email(wrap(mail.clone()))
        .with_audit(audit.clone()),
    );
    let repos = Arc::new(Repositories::new(
        Arc::new(MemoryMetadataStore::new()),
        objects.clone(),
        audit,
        access.clone(),
        clock,
        Rules::empty(),
    ));
    let app = router(AppState {
        repos,
        objects,
        access: access.clone(),
        auth: Arc::new(BearerAuth { access }),
        dev_auth: Some(Arc::new(DevHeaderAuth) as Arc<dyn AuthProvider>),
        trusted_proxies: if trust_forwarded {
            pyn_server::TrustedProxies::parse("10.0.0.1").unwrap()
        } else {
            Default::default()
        },
        updates: None,
        storage: Default::default(),
        certificate: Default::default(),
        ready: Default::default(),
    })
    .layer(axum::Extension(axum::extract::ConnectInfo(
        std::net::SocketAddr::from(([10, 0, 0, 1], 4000)),
    )));
    Server { app, mail }
}

fn server() -> Server {
    server_with(true, |_| {})
}

struct Reply {
    status: StatusCode,
    retry_after: Option<String>,
    body: Vec<u8>,
}

impl Reply {
    fn json<T: serde::de::DeserializeOwned>(&self) -> T {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| {
            panic!("{e}: {}", String::from_utf8_lossy(&self.body));
        })
    }

    fn code(&self) -> String {
        self.json::<api::ErrorBody>().code
    }
}

async fn send(app: &Router, req: Request<Body>) -> Reply {
    let r = app.clone().oneshot(req).await.unwrap();
    Reply {
        status: r.status(),
        retry_after: r
            .headers()
            .get("retry-after")
            .map(|v| v.to_str().unwrap().to_string()),
        body: r.into_body().collect().await.unwrap().to_bytes().to_vec(),
    }
}

fn post(uri: &str, body: serde_json::Value, from: Option<&str>) -> Request<Body> {
    // Error bodies echo the request id; a fixed one keeps two answers comparable.
    let mut req = Request::post(uri)
        .header("content-type", "application/json")
        .header("x-request-id", "same");
    if let Some(ip) = from {
        req = req.header("x-forwarded-for", ip);
    }
    req.body(Body::from(body.to_string())).unwrap()
}

fn as_admin(method: &str, uri: &str, body: Option<serde_json::Value>) -> Request<Body> {
    as_user("root", method, uri, body)
}

fn as_user(user: &str, method: &str, uri: &str, body: Option<serde_json::Value>) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .cred(&Cred::dev(user))
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap()
}

fn sign_up(name: &str, email: &str) -> serde_json::Value {
    serde_json::json!({"username": name, "password": PASSWORD, "email": email})
}

fn token_in(mail: &MemoryEmailSender) -> String {
    let body = mail.sent().last().expect("a message").body.clone();
    let (_, rest) = body.split_once("verify-email?token=").expect("a link");
    rest.split_whitespace().next().unwrap().to_string()
}

#[tokio::test]
async fn sign_up_then_verify_then_sign_in() {
    let s = server();
    let info = send(
        &s.app,
        Request::get("/v1/registration")
            .body(Body::empty())
            .unwrap(),
    )
    .await
    .json::<api::RegistrationInfo>();
    assert_eq!(
        (
            info.registration.as_str(),
            info.email_verification,
            info.approval
        ),
        ("open", true, false)
    );

    let r = send(
        &s.app,
        post("/v1/register", sign_up("alice", "alice@example.org"), None),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);
    assert_eq!(
        r.json::<api::Registered>(),
        api::Registered {
            user: "alice".into(),
            status: "pending_verification".into()
        }
    );
    assert_eq!(s.mail.sent()[0].to, "alice@example.org");

    let login = serde_json::json!({"username": "alice", "password": PASSWORD});
    let r = send(&s.app, post("/v1/login", login.clone(), None)).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::FORBIDDEN, "email_not_verified")
    );
    let r = send(&s.app, post("/v1/session", login.clone(), None)).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::FORBIDDEN, "email_not_verified")
    );

    let link_token = token_in(&s.mail);
    let r = send(
        &s.app,
        post(
            "/v1/register/verify",
            serde_json::json!({"token": link_token}),
            None,
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json::<api::Registered>().status, "active");
    assert_eq!(s.mail.sent()[1].subject, "Welcome to PYN");
    assert_eq!(
        send(&s.app, post("/v1/login", login, None)).await.status,
        StatusCode::OK
    );

    let again = send(
        &s.app,
        post(
            "/v1/register/verify",
            serde_json::json!({"token": link_token}),
            None,
        ),
    )
    .await;
    assert_eq!(
        (again.status, again.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_verification")
    );
}

#[tokio::test]
async fn an_address_is_required_and_a_wrong_password_reveals_nothing() {
    let s = server();
    let r = send(
        &s.app,
        post(
            "/v1/register",
            serde_json::json!({"username": "alice", "password": PASSWORD}),
            None,
        ),
    )
    .await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_request")
    );

    send(
        &s.app,
        post("/v1/register", sign_up("alice", "alice@example.org"), None),
    )
    .await;
    let wrong = send(
        &s.app,
        post(
            "/v1/login",
            serde_json::json!({"username": "alice", "password": "not the password"}),
            None,
        ),
    )
    .await;
    let unknown = send(
        &s.app,
        post(
            "/v1/login",
            serde_json::json!({"username": "nobody", "password": "not the password"}),
            None,
        ),
    )
    .await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
    assert_eq!(wrong.status, unknown.status);
    assert_eq!(
        wrong.body, unknown.body,
        "identical bodies for a real and an unknown user"
    );
}

#[tokio::test]
async fn signing_up_with_a_registered_address_gets_the_same_answer() {
    let s = server();
    send(
        &s.app,
        post("/v1/register", sign_up("alice", "alice@example.org"), None),
    )
    .await;
    send(
        &s.app,
        post(
            "/v1/register/verify",
            serde_json::json!({"token": token_in(&s.mail)}),
            None,
        ),
    )
    .await;

    let fresh = send(
        &s.app,
        post("/v1/register", sign_up("bob", "bob@example.org"), None),
    )
    .await;
    let taken = send(
        &s.app,
        post("/v1/register", sign_up("eve", "alice@example.org"), None),
    )
    .await;
    assert_eq!(fresh.status, taken.status);
    assert_eq!(
        fresh.json::<api::Registered>().status,
        taken.json::<api::Registered>().status
    );
    let notice = s.mail.sent().last().unwrap().clone();
    assert_eq!(notice.to, "alice@example.org");
    assert!(!notice.body.contains("verify-email"));
    let r = send(
        &s.app,
        post(
            "/v1/login",
            serde_json::json!({"username": "eve", "password": PASSWORD}),
            None,
        ),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::UNAUTHORIZED,
        "no account exists for eve"
    );
}

#[tokio::test]
async fn resending_always_answers_accepted() {
    let s = server();
    send(
        &s.app,
        post("/v1/register", sign_up("alice", "alice@example.org"), None),
    )
    .await;
    for email in ["alice@example.org", "nobody@example.org", "junk"] {
        let r = send(
            &s.app,
            post(
                "/v1/register/resend",
                serde_json::json!({"email": email}),
                None,
            ),
        )
        .await;
        assert_eq!(r.status, StatusCode::ACCEPTED, "{email}");
        assert!(r.body.is_empty());
    }
    assert_eq!(
        s.mail.sent().len(),
        2,
        "only the real pending address got a second message"
    );
}

#[tokio::test]
async fn sign_ups_are_limited_per_client_address_with_retry_after() {
    let s = server_with(true, |c| {
        c.require_email_verification = false;
        c.limits = RateLimits {
            register_per_client: 2,
            ..RateLimits::default()
        };
    });
    let join = |n: &str| serde_json::json!({"username": n, "password": PASSWORD});
    for n in ["user1", "user2"] {
        let r = send(&s.app, post("/v1/register", join(n), Some("203.0.113.9"))).await;
        assert_eq!(r.status, StatusCode::CREATED);
    }
    let r = send(
        &s.app,
        post("/v1/register", join("user3"), Some("203.0.113.9")),
    )
    .await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(r.code(), "too_many_attempts");
    let wait: i64 = r.retry_after.expect("Retry-After").parse().unwrap();
    assert!((1..=3600).contains(&wait));

    let r = send(
        &s.app,
        post("/v1/register", join("user3"), Some("198.51.100.1")),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::CREATED,
        "another address is unaffected"
    );
    let r = send(
        &s.app,
        post(
            "/v1/register",
            join("user4"),
            Some("203.0.113.9, 198.51.100.7"),
        ),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::CREATED,
        "the last forwarded entry is the client"
    );
}

#[tokio::test]
async fn the_forwarded_header_is_ignored_unless_trusted() {
    let s = server_with(false, |c| {
        c.require_email_verification = false;
        c.limits = RateLimits {
            register_per_client: 1,
            ..RateLimits::default()
        };
    });
    for (n, address, want) in [
        ("user1", "203.0.113.9", StatusCode::CREATED),
        ("user2", "198.51.100.1", StatusCode::TOO_MANY_REQUESTS),
    ] {
        let r = send(
            &s.app,
            post(
                "/v1/register",
                serde_json::json!({"username": n, "password": PASSWORD}),
                Some(address),
            ),
        )
        .await;
        assert_eq!(
            r.status, want,
            "both count against the connection's address"
        );
    }
}

#[tokio::test]
async fn failed_sign_ins_lock_out_a_client_address() {
    let s = server_with(true, |c| {
        c.require_email_verification = false;
        c.limits = RateLimits {
            sign_in_per_client: 2,
            ..RateLimits::default()
        };
    });
    send(
        &s.app,
        post(
            "/v1/register",
            serde_json::json!({"username": "alice", "password": PASSWORD}),
            None,
        ),
    )
    .await;
    let bad = |n: &str| serde_json::json!({"username": n, "password": "not the password"});
    for n in ["a", "b"] {
        let r = send(&s.app, post("/v1/session", bad(n), Some("203.0.113.9"))).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    }
    let good = serde_json::json!({"username": "alice", "password": PASSWORD});
    let r = send(
        &s.app,
        post("/v1/session", good.clone(), Some("203.0.113.9")),
    )
    .await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(r.retry_after.is_some());
    let r = send(&s.app, post("/v1/session", good, Some("198.51.100.1"))).await;
    assert_eq!(r.status, StatusCode::OK);
}

#[tokio::test]
async fn approval_is_an_administrators_decision_and_is_logged() {
    let s = server_with(true, |c| c.require_approval = true);
    let info = send(
        &s.app,
        Request::get("/v1/registration")
            .body(Body::empty())
            .unwrap(),
    )
    .await
    .json::<api::RegistrationInfo>();
    assert!(info.approval);

    send(
        &s.app,
        post("/v1/register", sign_up("alice", "alice@example.org"), None),
    )
    .await;
    let r = send(
        &s.app,
        post(
            "/v1/register/verify",
            serde_json::json!({"token": token_in(&s.mail)}),
            None,
        ),
    )
    .await;
    assert_eq!(r.json::<api::Registered>().status, "pending_approval");
    let login = serde_json::json!({"username": "alice", "password": PASSWORD});
    let r = send(&s.app, post("/v1/login", login.clone(), None)).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::FORBIDDEN, "approval_pending")
    );

    let r = send(
        &s.app,
        as_admin("GET", "/v1/admin/users?status=pending_approval", None),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let waiting = r.json::<Vec<api::AccountInfo>>();
    assert_eq!(waiting.len(), 1);
    assert_eq!(
        (
            waiting[0].user.as_str(),
            waiting[0].email.as_deref(),
            waiting[0].email_verified,
            waiting[0].status.as_str()
        ),
        ("alice", Some("alice@example.org"), true, "pending_approval")
    );

    let r = send(
        &s.app,
        as_admin("POST", "/v1/admin/users/alice/approve", None),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json::<api::AccountInfo>().status, "active");
    let r = send(&s.app, post("/v1/login", login, None)).await;
    assert_eq!(r.status, StatusCode::OK);

    let r = send(
        &s.app,
        as_admin("POST", "/v1/admin/users/alice/approve", None),
    )
    .await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_request")
    );
    let page = send(&s.app, as_admin("GET", "/v1/admin/audit", None))
        .await
        .json::<api::AuditPage>();
    assert_eq!(page.entries.len(), 1);
    assert_eq!(page.entries[0].action, "account_approved");
}

#[tokio::test]
async fn disabling_an_account_ends_its_access_and_enabling_restores_it() {
    let s = server_with(true, |c| c.require_email_verification = false);
    let join = serde_json::json!({"username": "alice", "password": PASSWORD});
    send(&s.app, post("/v1/register", join.clone(), None)).await;

    let r = send(&s.app, post("/v1/login", join.clone(), None)).await;
    let token = r.json::<api::CreatedToken>().token;
    let bearer = |t: &str| {
        Request::get("/v1/me")
            .cred(&Cred::bearer(t))
            .body(Body::empty())
            .unwrap()
    };
    let me = send(&s.app, bearer(&token)).await;
    let account = me.json::<api::Account>();
    assert!(account.id.starts_with('u') && account.id.len() == 25);
    assert_eq!(
        account,
        api::Account {
            access_session: None,
            id: account.id.clone(),
            user: "alice".into(),
            admin: false,
            has_password: Some(true),
            profile: api::Profile {
                visibility: Some(api::ProfileVisibility::default()),
                ..Default::default()
            },
            password_change_required: false,
            two_factor_required: None,
            commit_email: Some(format!("{}+alice@users.noreply.pyn.example", account.id)),
            credential: Some(api::CallingCredential {
                agent: None,
                kind: api::CredentialKind::Token,
                full_scope: true,
            }),
        }
    );

    let r = send(
        &s.app,
        as_admin(
            "POST",
            "/v1/admin/users/alice/disable",
            Some(serde_json::json!({"reason": "spam"})),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let disabled = r.json::<api::AccountInfo>();
    assert_eq!(
        (
            disabled.status.as_str(),
            disabled.disabled_reason.as_deref()
        ),
        ("disabled", Some("spam"))
    );
    assert!(disabled.disabled_at.is_some());

    let r = send(&s.app, bearer(&token)).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::FORBIDDEN, "account_disabled")
    );
    let r = send(&s.app, post("/v1/session", join.clone(), None)).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::FORBIDDEN, "account_disabled")
    );

    let r = send(
        &s.app,
        as_admin("POST", "/v1/admin/users/alice/enable", None),
    )
    .await;
    assert_eq!(r.json::<api::AccountInfo>().status, "active");
    assert_eq!(send(&s.app, bearer(&token)).await.status, StatusCode::OK);

    let r = send(
        &s.app,
        as_admin(
            "POST",
            "/v1/admin/users/ghost/disable",
            Some(serde_json::json!({})),
        ),
    )
    .await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::NOT_FOUND, "user_not_found")
    );

    let r = send(&s.app, as_admin("GET", "/v1/admin/audit", None)).await;
    let page = r.json::<api::AuditPage>();
    let actions: Vec<_> = page.entries.iter().map(|e| e.action.as_str()).collect();
    assert_eq!(actions, ["account_enabled", "account_disabled"]);
    assert_eq!(page.entries[1].actor, "root");
    assert!(page.entries[1].detail.contains("spam"));
}

#[tokio::test]
async fn an_ordinary_account_cannot_reach_the_admin_routes() {
    let s = server_with(true, |c| c.require_email_verification = false);
    send(
        &s.app,
        post(
            "/v1/register",
            serde_json::json!({"username": "alice", "password": PASSWORD}),
            None,
        ),
    )
    .await;
    let r = send(
        &s.app,
        post(
            "/v1/login",
            serde_json::json!({"username": "alice", "password": PASSWORD}),
            None,
        ),
    )
    .await;
    let token = r.json::<api::CreatedToken>().token;
    for (method, uri) in [
        ("GET", "/v1/admin/users"),
        ("GET", "/v1/admin/audit"),
        ("POST", "/v1/admin/users/alice/enable"),
    ] {
        let r = send(
            &s.app,
            Request::builder()
                .method(method)
                .uri(uri)
                .cred(&Cred::bearer(&token))
                .header("content-type", "application/json")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(
            (r.status, r.code().as_str()),
            (StatusCode::FORBIDDEN, "server_admin_required"),
            "{method} {uri}"
        );
    }
    let r = send(
        &s.app,
        Request::get("/v1/admin/users").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
}

async fn sign_in_token(s: &Server, name: &str) -> String {
    let body = serde_json::json!({"username": name, "password": PASSWORD});
    send(&s.app, post("/v1/register", body.clone(), None)).await;
    let r = send(&s.app, post("/v1/login", body, None)).await;
    r.json::<api::CreatedToken>().token
}

fn with_bearer(method: &str, uri: &str, token: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .cred(&Cred::bearer(token))
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn administrators_are_granted_and_revoked_over_the_admin_route() {
    let s = server_with(true, |c| c.require_email_verification = false);
    let alice = sign_in_token(&s, "alice").await;
    let bob = sign_in_token(&s, "bob").await;
    let uri = "/v1/admin/users/alice/admin";

    let r = send(
        &s.app,
        with_bearer("PUT", "/v1/admin/users/bob/admin", &alice),
    )
    .await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::FORBIDDEN, "server_admin_required")
    );
    let r = send(&s.app, as_admin("PUT", "/v1/admin/users/ghost/admin", None)).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::NOT_FOUND, "user_not_found")
    );

    let r = send(&s.app, as_admin("PUT", uri, None)).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.json::<api::AccountInfo>().admin);
    let r = send(&s.app, as_admin("PUT", uri, None)).await;
    assert!(r.json::<api::AccountInfo>().admin);

    let r = send(
        &s.app,
        with_bearer("PUT", "/v1/admin/users/bob/admin", &alice),
    )
    .await;
    assert!(r.json::<api::AccountInfo>().admin);
    let r = send(&s.app, with_bearer("DELETE", uri, &bob)).await;
    assert!(!r.json::<api::AccountInfo>().admin);
    let r = send(&s.app, with_bearer("DELETE", uri, &alice)).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);

    let r = send(
        &s.app,
        with_bearer("DELETE", "/v1/admin/users/bob/admin", &bob),
    )
    .await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::CONFLICT, "last_server_admin")
    );

    let page = send(&s.app, as_admin("GET", "/v1/admin/audit", None))
        .await
        .json::<api::AuditPage>();
    let seen: Vec<_> = page
        .entries
        .iter()
        .rev()
        .map(|e| (e.actor.as_str(), e.action.as_str(), e.detail.as_str()))
        .collect();
    assert_eq!(
        seen,
        [
            ("root", "admin_granted", "alice made an administrator"),
            ("alice", "admin_granted", "bob made an administrator"),
            ("bob", "admin_revoked", "alice no longer an administrator"),
        ]
    );
}

#[tokio::test]
async fn the_development_identity_is_reported_as_an_administrator() {
    let s = server_with(true, |c| c.require_email_verification = false);
    let r = send(&s.app, as_user("root", "GET", "/v1/me", None)).await;
    assert!(r.json::<api::Account>().admin, "the development identity");
}

#[tokio::test]
async fn a_device_that_signed_in_is_outside_the_cap_on_unfamiliar_ones() {
    let s = server_with(true, |c| {
        c.require_email_verification = false;
        c.limits = RateLimits {
            sign_in_unfamiliar: 2,
            ..RateLimits::default()
        };
    });
    let good = serde_json::json!({"username": "alice", "password": PASSWORD});
    send(&s.app, post("/v1/register", good.clone(), None)).await;
    let web = s
        .app
        .clone()
        .oneshot(post("/v1/session", good.clone(), Some("198.51.100.1")))
        .await
        .unwrap();
    let cookie = web
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap())
        .find(|v| {
            v.trim_start_matches(api::HOST_COOKIE_PREFIX)
                .starts_with(api::DEVICE_COOKIE_PREFIX)
        })
        .unwrap()
        .to_string();
    assert!(cookie.contains("; HttpOnly"), "{cookie}");
    let cookie = cookie.split(';').next().unwrap();
    let cli = send(
        &s.app,
        post("/v1/login", good.clone(), Some("198.51.100.2")),
    )
    .await;
    let proof = cli.json::<api::CreatedToken>().device_proof.unwrap();

    for from in ["203.0.113.1", "203.0.113.2"] {
        let bad = serde_json::json!({"username": "alice", "password": "not the password"});
        send(&s.app, post("/v1/session", bad, Some(from))).await;
    }
    let r = send(&s.app, post("/v1/login", good.clone(), Some("203.0.113.3"))).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);

    let mut with_proof = good.clone();
    with_proof["device_proof"] = proof.into();
    let r = send(&s.app, post("/v1/login", with_proof, Some("203.0.113.4"))).await;
    assert_eq!(r.status, StatusCode::OK);
    let mut with_cookie = post("/v1/session", good, Some("203.0.113.5"));
    with_cookie
        .headers_mut()
        .insert("cookie", cookie.parse().unwrap());
    with_cookie
        .headers_mut()
        .insert("origin", "https://pyn.example".parse().unwrap());
    assert_eq!(send(&s.app, with_cookie).await.status, StatusCode::OK);

    let change = serde_json::json!({"current": PASSWORD, "new": "another long password"});
    let changed = s
        .app
        .clone()
        .oneshot(as_user("alice", "PUT", "/v1/me/password", Some(change)))
        .await
        .unwrap();
    assert_eq!(changed.status(), StatusCode::NO_CONTENT);
    let set = changed.headers()["set-cookie"].to_str().unwrap();
    assert!(
        set.trim_start_matches(api::HOST_COOKIE_PREFIX)
            .starts_with(api::DEVICE_COOKIE_PREFIX),
        "{set}"
    );
}

#[tokio::test]
async fn administrators_see_the_protections_before_opening_registration() {
    let s = server_with(true, |c| c.require_approval = true);
    let fields = |r: Reply| {
        let i = r.json::<api::RegistrationInfo>();
        (i.registration, i.email_verification, i.approval)
    };
    let closed = serde_json::json!({"registration": "closed"});
    let set = as_admin("PUT", "/v1/admin/registration", Some(closed));
    let set = send(&s.app, set).await;
    assert_eq!(fields(set), ("closed".into(), true, true));
    let seen = send(&s.app, as_admin("GET", "/v1/admin/registration", None)).await;
    assert_eq!(fields(seen), ("closed".into(), true, true));
    let public = Request::get("/v1/registration")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        fields(send(&s.app, public).await),
        ("closed".into(), false, false)
    );
}

#[tokio::test]
async fn an_owner_name_answers_its_kind_and_every_other_name_the_same_not_found() {
    let s = server_with(true, |c| {
        c.require_approval = true;
        c.access_mode = AccessMode::Public;
    });
    for name in ["alice", "bob", "carol", "dave"] {
        let body = sign_up(name, &format!("{name}@example.org"));
        let r = send(&s.app, post("/v1/register", body, None)).await;
        assert_eq!(r.status, StatusCode::CREATED);
        if name != "dave" {
            let token = serde_json::json!({"token": token_in(&s.mail)});
            let r = send(&s.app, post("/v1/register/verify", token, None)).await;
            assert_eq!(r.json::<api::Registered>().status, "pending_approval");
        }
    }
    for (uri, body) in [
        ("/v1/admin/users/alice/approve", None),
        ("/v1/admin/users/bob/approve", None),
        (
            "/v1/admin/users/bob/disable",
            Some(serde_json::json!({"reason": "left"})),
        ),
    ] {
        let r = send(&s.app, as_admin("POST", uri, body)).await;
        assert_eq!(r.status, StatusCode::OK, "{uri}");
    }
    let body = serde_json::json!({"name": "acme"});
    let r = send(&s.app, as_user("alice", "POST", "/v1/orgs", Some(body))).await;
    assert_eq!(r.status, StatusCode::CREATED);

    let uri = |name: &str| format!("/v1/owners/{name}");
    let signed_out = |name: &str| {
        Request::get(uri(name))
            .header("x-request-id", "same")
            .body(Body::empty())
            .unwrap()
    };
    for (asked, name, kind) in [
        ("alice", "alice", "user"),
        ("Alice", "alice", "user"),
        ("acme", "acme", "org"),
    ] {
        for req in [
            signed_out(asked),
            as_user("alice", "GET", &uri(asked), None),
        ] {
            let r = send(&s.app, req).await;
            assert_eq!(r.status, StatusCode::OK, "{asked}");
            assert_eq!(
                r.json::<serde_json::Value>(),
                serde_json::json!({"name": name, "kind": kind})
            );
        }
    }
    let answer = async |name: &str| {
        let r = send(&s.app, signed_out(name)).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{name}");
        assert_eq!(r.code(), "owner_not_found", "{name}");
        String::from_utf8(r.body).unwrap().replace(name, "NAME")
    };
    let missing = answer("ghost").await;
    for (name, why) in [
        ("bob", "disabled"),
        ("carol", "unapproved"),
        ("dave", "unverified"),
    ] {
        assert_eq!(answer(name).await, missing, "{why}");
    }
}

fn reset_token(mail: &MemoryEmailSender) -> String {
    let body = mail.sent().last().expect("a message").body.clone();
    let (_, rest) = body.split_once("reset-password?token=").expect("a link");
    rest.split_whitespace().next().unwrap().to_string()
}

async fn wait_for_mail(mail: &MemoryEmailSender, count: usize) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while mail.sent().len() < count {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the message was sent");
}

/// Holds every message once `blocked` is set, until `release` is notified.
struct SlowMail {
    inner: Arc<MemoryEmailSender>,
    blocked: Arc<std::sync::atomic::AtomicBool>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl pyn_core::EmailSender for SlowMail {
    async fn send(&self, message: pyn_core::EmailMessage) -> pyn_core::Result<()> {
        if self.blocked.load(std::sync::atomic::Ordering::SeqCst) {
            self.release.notified().await;
        }
        self.inner.send(message).await
    }
}

#[tokio::test]
async fn asking_for_a_reset_answers_before_the_message_is_sent() {
    let blocked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let release = Arc::new(tokio::sync::Notify::new());
    let (b, r) = (blocked.clone(), release.clone());
    let s = server_using(
        true,
        |_| {},
        move |inner| {
            Arc::new(SlowMail {
                inner,
                blocked: b,
                release: r,
            })
        },
    );
    send(
        &s.app,
        post("/v1/register", sign_up("alice", "alice@example.org"), None),
    )
    .await;
    send(
        &s.app,
        post(
            "/v1/register/verify",
            serde_json::json!({"token": token_in(&s.mail)}),
            None,
        ),
    )
    .await;
    let sent = s.mail.sent().len();
    blocked.store(true, std::sync::atomic::Ordering::SeqCst);

    let ask = send(
        &s.app,
        post(
            "/v1/password-reset",
            serde_json::json!({"account": "alice"}),
            None,
        ),
    );
    let reply = tokio::time::timeout(std::time::Duration::from_secs(2), ask)
        .await
        .expect("answered while the sender is stuck");
    assert_eq!(reply.status, StatusCode::ACCEPTED);
    assert_eq!(s.mail.sent().len(), sent);
    release.notify_one();
    wait_for_mail(&s.mail, sent + 1).await;
}

async fn sign_in_options(app: &Router) -> api::SignInOptions {
    send(
        app,
        Request::get("/v1/sign-in-options")
            .body(Body::empty())
            .unwrap(),
    )
    .await
    .json()
}

#[tokio::test]
async fn a_forgotten_password_is_reset_by_email() {
    let s = server();
    assert!(sign_in_options(&s.app).await.password_reset);
    send(
        &s.app,
        post("/v1/register", sign_up("alice", "alice@example.org"), None),
    )
    .await;
    send(
        &s.app,
        post(
            "/v1/register/verify",
            serde_json::json!({"token": token_in(&s.mail)}),
            None,
        ),
    )
    .await;
    let sent = s.mail.sent().len();

    let known = send(
        &s.app,
        post(
            "/v1/password-reset",
            serde_json::json!({"account": "alice"}),
            None,
        ),
    )
    .await;
    let unknown = send(
        &s.app,
        post(
            "/v1/password-reset",
            serde_json::json!({"account": "nobody"}),
            None,
        ),
    )
    .await;
    assert_eq!(known.status, StatusCode::ACCEPTED);
    assert_eq!((known.status, &known.body), (unknown.status, &unknown.body));
    wait_for_mail(&s.mail, sent + 1).await;
    assert_eq!(s.mail.sent().len(), sent + 1);

    let token = reset_token(&s.mail);
    let url = "/v1/password-reset/confirm";
    let weak = send(
        &s.app,
        post(
            url,
            serde_json::json!({"token": token, "new": "short"}),
            None,
        ),
    )
    .await;
    assert_eq!(weak.status, StatusCode::BAD_REQUEST);
    let done = send(
        &s.app,
        post(
            url,
            serde_json::json!({"token": token, "new": "a brand new passphrase"}),
            None,
        ),
    )
    .await;
    assert_eq!(done.status, StatusCode::NO_CONTENT);
    let login = |password: &str| {
        post(
            "/v1/login",
            serde_json::json!({"username": "alice", "password": password}),
            None,
        )
    };
    assert_eq!(
        send(&s.app, login("a brand new passphrase")).await.status,
        StatusCode::OK
    );
    assert_eq!(
        send(&s.app, login(PASSWORD)).await.status,
        StatusCode::UNAUTHORIZED
    );
    let again = send(
        &s.app,
        post(
            url,
            serde_json::json!({"token": token, "new": "one more passphrase"}),
            None,
        ),
    )
    .await;
    assert_eq!(
        (again.status, again.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_password_reset")
    );
}

#[tokio::test]
async fn asking_for_resets_is_rate_limited_and_can_be_turned_off() {
    let s = server();
    let limit = RateLimits::default().sign_in_per_account;
    let ask = || {
        post(
            "/v1/password-reset",
            serde_json::json!({"account": "nobody"}),
            None,
        )
    };
    for _ in 0..limit {
        assert_eq!(send(&s.app, ask()).await.status, StatusCode::ACCEPTED);
    }
    let r = send(&s.app, ask()).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::TOO_MANY_REQUESTS, "too_many_attempts")
    );
    assert!(r.retry_after.is_some());

    let off = server_with(true, |c| c.password_reset = false);
    assert!(!sign_in_options(&off.app).await.password_reset);
    let r = send(&off.app, ask()).await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::NOT_FOUND, "password_reset_off")
    );
}
