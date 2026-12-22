//! Administrator access sessions (decision #1024): start, reason, one hour, early end, what the session reaches,
//! the audit trail and the account's notification.

use crate::cred;
use cred::{Cred, WithCred};
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use chrono::{Duration, TimeZone, Utc};
use http_body_util::BodyExt;
use pyn_core::memory::{
    MemoryAccessStore, MemoryAuditStore, MemoryMetadataStore, MemoryObjectStore,
};
use pyn_core::{
    AccessConfig, AccessService, AccessStore, AuditAction, AuditQuery, AuditScope, AuditStore,
    AuthProvider, ManualClock, RegistrationMode, Repositories, Rules, UserId,
};
use pyn_proto as api;
use pyn_server::auth::{BearerAuth, DevHeaderAuth};
use pyn_server::{AppState, router};
use serde_json::{Value, json};
use tower::ServiceExt;

const PASSWORD: &str = "correct horse battery";

struct QuickPasswords;

#[async_trait::async_trait]
impl pyn_core::PasswordWorker for QuickPasswords {
    async fn hash(&self, password: &str) -> pyn_core::Result<String> {
        Ok(format!("quick:{password}"))
    }

    async fn verify(&self, password: &str, hash: &str) -> pyn_core::Result<bool> {
        Ok(hash == format!("quick:{password}"))
    }
}

struct World {
    app: Router,
    clock: Arc<ManualClock>,
    access: Arc<AccessService>,
    store: Arc<MemoryAccessStore>,
    audit: Arc<MemoryAuditStore>,
    /// The administrator's browser.
    root: Cred,
}

async fn world() -> World {
    let clock = Arc::new(ManualClock::new(
        Utc.with_ymd_and_hms(2026, 11, 20, 9, 0, 0).unwrap(),
    ));
    let objects = Arc::new(MemoryObjectStore::new());
    let audit = Arc::new(MemoryAuditStore::new());
    let meta = Arc::new(MemoryMetadataStore::new());
    let store = Arc::new(MemoryAccessStore::new());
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
        .with_passwords(Arc::new(QuickPasswords))
        .with_registry(meta.clone())
        .with_audit(audit.clone()),
    );
    access.admin_for_tests(&UserId::new("root")).await.unwrap();
    let (cookie, csrf) = access
        .session_for_tests(&UserId::new("root"))
        .await
        .unwrap();
    let repos = Arc::new(Repositories::new(
        meta,
        objects.clone(),
        audit.clone(),
        access.clone(),
        clock.clone(),
        Rules::empty(),
    ));
    let app = router(AppState {
        repos,
        objects,
        access: access.clone(),
        auth: Arc::new(BearerAuth {
            access: access.clone(),
        }),
        dev_auth: Some(Arc::new(DevHeaderAuth) as Arc<dyn AuthProvider>),
        trusted_proxies: Default::default(),
        updates: None,
        storage: Default::default(),
        certificate: Default::default(),
        ready: Default::default(),
    });
    World {
        app,
        clock,
        access,
        store,
        audit,
        root: Cred::session(&cookie, &csrf),
    }
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Reply {
    fn json<T: serde::de::DeserializeOwned>(&self) -> T {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&self.body)))
    }

    fn code(&self) -> String {
        serde_json::from_slice::<api::ErrorBody>(&self.body)
            .map(|e| e.code)
            .unwrap_or_default()
    }

    fn is(&self, status: StatusCode, code: &str) -> bool {
        self.status == status && self.code() == code
    }
}

trait AsCred {
    fn as_cred(&self) -> Cred;
}

impl AsCred for str {
    fn as_cred(&self) -> Cred {
        Cred::who(self)
    }
}

impl AsCred for String {
    fn as_cred(&self) -> Cred {
        Cred::who(self)
    }
}

impl AsCred for Cred {
    fn as_cred(&self) -> Cred {
        self.clone()
    }
}

async fn send<W: AsCred + ?Sized>(
    app: &Router,
    who: &W,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> Reply {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .cred(&who.as_cred())
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap();
    let r = app.clone().oneshot(req).await.unwrap();
    Reply {
        status: r.status(),
        headers: r.headers().clone(),
        body: r.into_body().collect().await.unwrap().to_bytes().to_vec(),
    }
}

/// Registers the account and returns its sign-in token.
async fn sign_up(w: &World, name: &str) -> String {
    let body = json!({"username": name, "password": PASSWORD});
    let r = send(&w.app, "", "POST", "/v1/register", Some(body.clone())).await;
    assert_eq!(r.status, StatusCode::CREATED);
    send(&w.app, "", "POST", "/v1/login", Some(body))
        .await
        .json::<api::CreatedToken>()
        .token
}

/// Starts a session; "root" means the administrator's browser, anything else the credential it names.
async fn start(w: &World, who: &str, user: &str, body: Value) -> Reply {
    let cred = match who {
        "root" => w.root.clone(),
        other => Cred::who(other),
    };
    let uri = format!("/v1/admin/users/{user}/access-sessions");
    send(&w.app, &cred, "POST", &uri, Some(body)).await
}

/// The administrator's browser once it holds the cookie a successful start set.
fn acting(w: &World, started: &Reply) -> Cred {
    assert_eq!(started.status, StatusCode::CREATED, "{}", started.code());
    let Cred::Session { cookie, .. } = &w.root else {
        unreachable!("root is a web session");
    };
    Cred::Acting {
        cookie: cookie.clone(),
        csrf: started.json::<api::StartedAccessSession>().csrf_token,
        access: cred::set_cookie_value(&started.headers, api::ACCESS_SESSION_COOKIE).unwrap(),
    }
}

/// Alice with a private repository and an organization repository, and a session of root on her.
struct Scene {
    w: World,
    alice: String,
    session: Cred,
    id: String,
}

async fn scene() -> Scene {
    let w = world().await;
    let alice = sign_up(&w, "alice").await;
    for (owner, name) in [("alice", "game")] {
        let r = send(
            &w.app,
            &alice,
            "POST",
            "/v1/repos",
            Some(json!({"starter_policy": false, "owner": owner, "name": name})),
        )
        .await;
        assert_eq!(r.status, StatusCode::CREATED);
    }
    let r = send(
        &w.app,
        &alice,
        "POST",
        "/v1/orgs",
        Some(json!({"name": "acme"})),
    )
    .await;
    assert!(r.status.is_success(), "{}", r.code());
    let r = send(
        &w.app,
        &alice,
        "POST",
        "/v1/repos",
        Some(json!({"starter_policy": false, "owner": "acme", "name": "tools"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let r = start(&w, "root", "alice", json!({"reason": "abuse_report"})).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.code());
    let session = acting(&w, &r);
    let id = r.json::<api::StartedAccessSession>().info.id;
    Scene {
        w,
        alice,
        session,
        id,
    }
}

fn account_log(w: &World, id: &str) -> AuditScope {
    let _ = w;
    AuditScope::Account(pyn_core::AccountId::new(id))
}

async fn account_id(w: &World, user: &str) -> String {
    let who = pyn_core::Identity {
        user: UserId::new("root"),
        credential: pyn_core::Credential::Unrestricted,
    };
    w.access
        .list_accounts(&who, None, 100)
        .await
        .unwrap()
        .into_iter()
        .find(|a| a.user.as_str() == user)
        .unwrap()
        .id
        .to_string()
}

async fn log(w: &World, scope: &AuditScope) -> Vec<pyn_core::AuditEvent> {
    let mut events = w
        .audit
        .list(
            scope,
            &AuditQuery {
                limit: 500,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    events.reverse();
    pyn_core::integrity::check_events(scope, events).unwrap()
}

#[tokio::test]
async fn only_a_server_administrator_can_start_a_session() {
    let w = world().await;
    let alice = sign_up(&w, "alice").await;
    let bob = sign_up(&w, "bob").await;
    let body = json!({"reason": "abuse_report"});
    let r = start(&w, &bob, "alice", body.clone()).await;
    assert!(r.is(StatusCode::FORBIDDEN, "server_admin_required"));
    let r = start(&w, "", "alice", body.clone()).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let r = start(&w, "root", "alice", body.clone()).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let info = r.json::<api::StartedAccessSession>().info;
    assert_eq!((info.admin.as_str(), info.user.as_str()), ("root", "alice"));
    assert_eq!(info.expires_at - info.started_at, Duration::hours(1));
    let r = start(&w, "root", "nobody", body.clone()).await;
    assert!(r.is(StatusCode::NOT_FOUND, "user_not_found"));
    let r = start(&w, "root", "root", body).await;
    assert!(
        r.is(StatusCode::BAD_REQUEST, "invalid_request"),
        "own account"
    );
    let _ = alice;
}

#[tokio::test]
async fn a_session_needs_a_reason_from_the_list_and_notes_for_other() {
    let w = world().await;
    sign_up(&w, "alice").await;
    for bad in [
        json!({"reason": "curiosity"}),
        json!({"reason": "other"}),
        json!({"reason": "other", "notes": "   "}),
        json!({"reason": "abuse_report", "notes": "x".repeat(501)}),
    ] {
        let r = start(&w, "root", "alice", bad.clone()).await;
        assert!(r.is(StatusCode::BAD_REQUEST, "invalid_request"), "{bad}");
    }
    for ok in [
        json!({"reason": "abuse_report"}),
        json!({"reason": "security_incident", "notes": "optional"}),
        json!({"reason": "support_request"}),
        json!({"reason": "legal_request"}),
        json!({"reason": "other", "notes": "a ticket number"}),
    ] {
        let r = start(&w, "root", "alice", ok.clone()).await;
        assert_eq!(r.status, StatusCode::CREATED, "{ok}");
    }
}

#[tokio::test]
async fn a_one_time_password_does_not_bind_an_access_session() {
    let s = scene().await;
    s.w.store
        .set_password_change_required(&UserId::new("alice"), true)
        .await
        .unwrap();
    let uri = "/v1/repos/alice/game/locks";
    let r = send(&s.w.app, &s.alice, "GET", uri, None).await;
    assert!(r.is(StatusCode::FORBIDDEN, "password_change_required"));
    let r = send(&s.w.app, &s.session, "GET", uri, None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.code());
}

#[tokio::test]
async fn a_session_lasts_an_hour_and_never_extends_itself() {
    let s = scene().await;
    async fn me(s: &Scene) -> Reply {
        send(&s.w.app, &s.session, "GET", "/v1/me", None).await
    }
    let r = me(&s).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json::<api::Account>().user, "alice");
    s.w.clock.advance(Duration::minutes(59));
    assert_eq!(me(&s).await.status, StatusCode::OK);
    let listed = send(&s.w.app, "root", "GET", "/v1/admin/access-sessions", None)
        .await
        .json::<Vec<api::AccessSessionInfo>>();
    assert_eq!(
        listed[0].expires_at - listed[0].started_at,
        Duration::hours(1),
        "use did not extend it"
    );
    s.w.clock.advance(Duration::minutes(1));
    let r = me(&s).await;
    assert!(r.is(StatusCode::FORBIDDEN, "access_session_ended"));
    s.w.clock.advance(Duration::hours(5));
    assert!(
        me(&s)
            .await
            .is(StatusCode::FORBIDDEN, "access_session_ended"),
        "never falls back to the administrator"
    );
    let listed = send(&s.w.app, "root", "GET", "/v1/admin/access-sessions", None)
        .await
        .json::<Vec<api::AccessSessionInfo>>();
    assert_eq!(listed[0].state, "expired");
    assert_eq!(listed[0].ended_at, Some(listed[0].expires_at));
}

#[tokio::test]
async fn an_administrator_can_end_a_session_early() {
    let s = scene().await;
    let ok = send(&s.w.app, &s.session, "GET", "/v1/repos/alice/game", None).await;
    assert_eq!(ok.status, StatusCode::OK);
    async fn end(s: &Scene, who: &str) -> Reply {
        send(
            &s.w.app,
            who,
            "POST",
            &format!("/v1/admin/access-sessions/{}/end", s.id),
            None,
        )
        .await
    }
    let r = send(
        &s.w.app,
        &s.alice,
        "POST",
        &format!("/v1/admin/access-sessions/{}/end", s.id),
        None,
    )
    .await;
    assert!(r.is(StatusCode::FORBIDDEN, "server_admin_required"));
    let r = end(&s, "root").await;
    assert_eq!(r.status, StatusCode::OK);
    let info = r.json::<api::AccessSessionInfo>();
    assert_eq!(info.state, "ended");
    assert!(info.ended_at.is_some());
    let r = send(&s.w.app, &s.session, "GET", "/v1/repos/alice/game", None).await;
    assert!(r.is(StatusCode::FORBIDDEN, "access_session_ended"));
    assert_eq!(end(&s, "root").await.status, StatusCode::OK, "ending twice");
    let ended = log(&s.w, &AuditScope::Server)
        .await
        .into_iter()
        .filter(|e| e.action == AuditAction::AccessSessionEnded)
        .count();
    assert_eq!(ended, 1, "recorded once");
    let r = send(
        &s.w.app,
        "root",
        "POST",
        "/v1/admin/access-sessions/ffffffffffff/end",
        None,
    )
    .await;
    assert!(r.is(StatusCode::NOT_FOUND, "access_session_not_found"));
}

#[tokio::test]
async fn an_administrator_may_act_as_another_administrator() {
    let w = world().await;
    let body = json!({"reason": "security_incident"});
    w.access
        .admin_for_tests(&UserId::new("second"))
        .await
        .unwrap();
    let r = start(&w, "root", "second", body.clone()).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let session = acting(&w, &r);
    let r = send(&w.app, &session, "GET", "/v1/admin/audit", None).await;
    assert!(
        r.is(StatusCode::FORBIDDEN, "access_session_not_allowed"),
        "a session on an administrator does not administer the server"
    );
}

#[tokio::test]
async fn a_session_reaches_what_the_account_reaches() {
    let s = scene().await;
    let get = |uri: &'static str| send(&s.w.app, &s.session, "GET", uri, None);
    assert_eq!(get("/v1/repos/alice/game").await.status, StatusCode::OK);
    assert_eq!(
        get("/v1/repos/alice/game/files").await.status,
        StatusCode::OK
    );
    assert_eq!(get("/v1/repos/acme/tools").await.status, StatusCode::OK);
    let repos = get("/v1/repos").await.json::<api::RepoPage>().repos;
    let mut names: Vec<_> = repos
        .iter()
        .map(|r| format!("{}/{}", r.owner, r.name))
        .collect();
    names.sort();
    assert_eq!(names, ["acme/tools", "alice/game"]);
    let r = send(
        &s.w.app,
        &s.session,
        "POST",
        "/v1/repos/alice/game/changesets",
        Some(json!({"entries": [], "deletions": [], "message": "m"})),
    )
    .await;
    assert!(
        !r.is(StatusCode::FORBIDDEN, "access_session_not_allowed"),
        "repository work is the account's: {} {}",
        r.status,
        r.code()
    );
    let other = send(&s.w.app, &s.session, "GET", "/v1/repos/root/none", None).await;
    assert_eq!(
        other.status,
        StatusCode::NOT_FOUND,
        "no more than the account"
    );
}

#[tokio::test]
async fn a_session_is_refused_where_it_could_outlast_itself_or_widen() {
    let s = scene().await;
    let forbidden: [(&str, &str, Option<Value>); 17] = [
        ("POST", "/v1/tokens", Some(json!({"name": "t"}))),
        ("GET", "/v1/tokens", None),
        (
            "PUT",
            "/v1/me/password",
            Some(json!({"current_password": "x", "new_password": "y"})),
        ),
        ("POST", "/v1/me/two-factor/totp", Some(json!({}))),
        ("GET", "/v1/me/passkeys", None),
        (
            "POST",
            "/v1/keys",
            Some(json!({"title": "k", "key": "ssh-ed25519 AAAA"})),
        ),
        (
            "POST",
            "/v1/me/emails",
            Some(json!({"address": "a@example.com"})),
        ),
        (
            "PUT",
            "/v1/me/username",
            Some(json!({"username": "z", "password": "x"})),
        ),
        (
            "POST",
            "/v1/account/deletion",
            Some(json!({"password": "x"})),
        ),
        ("GET", "/v1/me/access-sessions", None),
        ("GET", "/v1/me/audit/verify", None),
        (
            "POST",
            "/v1/admin/users/alice/access-sessions",
            Some(json!({"reason": "abuse_report"})),
        ),
        ("GET", "/v1/admin/audit", None),
        ("PUT", "/v1/me/profile", Some(json!({}))),
        (
            "POST",
            "/v1/orgs/acme/members",
            Some(json!({"user": "root", "role": "owner"})),
        ),
        (
            "PUT",
            "/v1/repos/alice/game/members/root",
            Some(json!({"role": "admin"})),
        ),
        ("DELETE", "/v1/repos/alice/game", None),
    ];
    for (method, uri, body) in forbidden {
        let r = send(&s.w.app, &s.session, method, uri, body).await;
        assert!(
            r.is(StatusCode::FORBIDDEN, "access_session_not_allowed"),
            "{method} {uri}: {} {}",
            r.status,
            r.code()
        );
    }
    let still = send(&s.w.app, &s.alice, "GET", "/v1/repos/alice/game", None).await;
    assert_eq!(
        still.status,
        StatusCode::OK,
        "nothing changed for the account"
    );
}

#[tokio::test]
async fn the_account_sees_its_sessions_and_cannot_turn_them_off() {
    let s = scene().await;
    let r = send(&s.w.app, &s.session, "GET", "/v1/repos/alice/game", None).await;
    assert_eq!(r.status, StatusCode::OK);
    let mine = send(&s.w.app, &s.alice, "GET", "/v1/me/access-sessions", None)
        .await
        .json::<Vec<api::AccessSessionInfo>>();
    assert_eq!(mine.len(), 1);
    let info = &mine[0];
    assert_eq!(info.id, s.id);
    assert_eq!(
        (info.admin.as_str(), info.reason.as_str()),
        ("root", "abuse_report")
    );
    assert_eq!(info.state, "active");
    assert!(
        info.reached.iter().any(|c| c.method == "GET"
            && c.route == "/v1/repos/{owner}/{name}"
            && c.target == "alice/game"),
        "{:?}",
        info.reached
    );
    for (method, uri) in [
        ("DELETE", format!("/v1/me/access-sessions/{}", s.id)),
        ("PUT", "/v1/me/access-sessions".to_string()),
        ("PATCH", "/v1/me/access-sessions".to_string()),
        ("DELETE", format!("/v1/me/notices/{}", s.id)),
    ] {
        let r = send(&s.w.app, &s.alice, method, &uri, Some(json!({}))).await;
        assert!(
            matches!(
                r.status,
                StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
            ),
            "{method} {uri}: {}",
            r.status
        );
    }
    send(
        &s.w.app,
        "root",
        "POST",
        &format!("/v1/admin/access-sessions/{}/end", s.id),
        None,
    )
    .await;
    let mine = send(&s.w.app, &s.alice, "GET", "/v1/me/access-sessions", None)
        .await
        .json::<Vec<api::AccessSessionInfo>>();
    assert_eq!(mine.len(), 1, "still listed once over");
    assert_eq!(mine[0].state, "ended");
    let bob = sign_up(&s.w, "bob").await;
    let theirs = send(&s.w.app, &bob, "GET", "/v1/me/access-sessions", None)
        .await
        .json::<Vec<api::AccessSessionInfo>>();
    assert!(theirs.is_empty(), "an account sees only its own");
}

#[tokio::test]
async fn start_end_and_reach_are_in_both_logs_in_the_hash_chain() {
    let s = scene().await;
    for _ in 0..5 {
        send(&s.w.app, &s.session, "GET", "/v1/repos/alice/game", None).await;
    }
    send(
        &s.w.app,
        &s.session,
        "GET",
        "/v1/repos/alice/game/files",
        None,
    )
    .await;
    send(
        &s.w.app,
        &s.session,
        "POST",
        "/v1/tokens",
        Some(json!({"name": "t"})),
    )
    .await;
    send(
        &s.w.app,
        "root",
        "POST",
        &format!("/v1/admin/access-sessions/{}/end", s.id),
        None,
    )
    .await;
    let account = account_id(&s.w, "alice").await;
    for scope in [AuditScope::Server, account_log(&s.w, &account)] {
        let events = log(&s.w, &scope).await;
        let actions: Vec<_> = events
            .iter()
            .filter(|e| {
                matches!(
                    e.action.known(),
                    Some(
                        AuditAction::AccessSessionStarted
                            | AuditAction::AccessSessionReached
                            | AuditAction::AccessSessionEnded
                    )
                )
            })
            .collect();
        assert_eq!(
            actions.first().unwrap().action,
            AuditAction::AccessSessionStarted
        );
        assert_eq!(
            actions.last().unwrap().action,
            AuditAction::AccessSessionEnded
        );
        let reached: Vec<_> = actions
            .iter()
            .filter(|e| e.action == AuditAction::AccessSessionReached)
            .map(|e| e.detail.as_str())
            .collect();
        assert_eq!(
            reached.len(),
            3,
            "one entry per route, not per request: {reached:?}"
        );
        assert!(
            reached
                .iter()
                .any(|d| d.contains("reached: GET /v1/repos/{owner}/{name} on alice/game"))
        );
        assert!(
            reached
                .iter()
                .any(|d| d.contains("refused: POST /v1/tokens"))
        );
        assert!(
            actions
                .last()
                .unwrap()
                .detail
                .contains("7 requests over 3 routes")
        );
        assert!(actions.iter().all(|e| e.actor.as_str() == "root"));
        for pair in events.windows(2) {
            assert_eq!(
                pair[1].previous.as_deref(),
                Some(pair[0].hash.as_str()),
                "chained"
            );
        }
    }
    assert_eq!(
        log(&s.w, &account_log(&s.w, &account_id(&s.w, "root").await))
            .await
            .len(),
        0,
        "the administrator's own security log is untouched"
    );
    let page = send(&s.w.app, "root", "GET", "/v1/admin/audit", None)
        .await
        .json::<api::AuditPage>();
    assert!(
        page.entries
            .iter()
            .any(|e| e.action == "access_session_started")
    );
}

#[tokio::test]
async fn the_account_verifies_its_security_log_and_no_other() {
    async fn verify(s: &Scene, who: &str, query: &str) -> Reply {
        let uri = format!("/v1/me/audit/verify{query}");
        send(&s.w.app, who, "GET", &uri, None).await
    }
    let s = scene().await;
    for repo in ["/v1/repos/alice/game", "/v1/repos/acme/tools"] {
        send(&s.w.app, &s.session, "GET", repo, None).await;
    }
    let ids: Vec<i64> = log(&s.w, &account_log(&s.w, &account_id(&s.w, "alice").await))
        .await
        .iter()
        .map(|e| e.id)
        .collect();
    assert_eq!(ids.len(), 3, "started and two routes: {ids:?}");

    let report = verify(&s, &s.alice, "").await.json::<api::VerifyReport>();
    assert_eq!(report.audit_events, Some(3));
    assert!(report.problems.is_empty(), "{report:?}");
    assert_eq!(report.next_cursor, None);

    let bob = sign_up(&s.w, "bob").await;
    let theirs = verify(&s, &bob, "").await.json::<api::VerifyReport>();
    assert_eq!(theirs.audit_events, Some(0), "only the caller's own log");

    let r = verify(&s, &s.alice, "?cursor=t:0").await;
    assert!(
        r.is(StatusCode::BAD_REQUEST, "invalid_request"),
        "{}",
        r.code()
    );
    let r = verify(&s, "", "").await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);

    // A removed event passes the per-event check; only the link shows it.
    s.w.audit.remove(ids[1]);
    let report = verify(&s, &s.alice, "").await.json::<api::VerifyReport>();
    let broken: Vec<_> = report
        .problems
        .iter()
        .map(|p| (p.kind.as_str(), p.event))
        .collect();
    assert_eq!(broken, [("broken_link", Some(ids[2]))]);

    // 3 steps so far for alice; the rest of the minute's allowance, then refused.
    for _ in 3..30 {
        assert_eq!(verify(&s, &s.alice, "").await.status, StatusCode::OK);
    }
    let r = verify(&s, &s.alice, "").await;
    assert!(
        r.is(StatusCode::TOO_MANY_REQUESTS, "too_many_attempts"),
        "{}",
        r.code()
    );
}

#[tokio::test]
async fn an_expired_session_is_recorded_as_ended_at_its_expiry() {
    let s = scene().await;
    s.w.clock.advance(Duration::minutes(90));
    assert_eq!(
        s.w.access.finish_expired_access_sessions().await.unwrap(),
        1
    );
    assert_eq!(
        s.w.access.finish_expired_access_sessions().await.unwrap(),
        0
    );
    let events = log(&s.w, &AuditScope::Server).await;
    let ended: Vec<_> = events
        .iter()
        .filter(|e| e.action == AuditAction::AccessSessionEnded)
        .collect();
    assert_eq!(ended.len(), 1);
    let started = events
        .iter()
        .find(|e| e.action == AuditAction::AccessSessionStarted)
        .unwrap();
    assert_eq!(ended[0].at - started.at, Duration::hours(1));
    assert!(ended[0].detail.contains("expired"));
}

#[tokio::test]
async fn a_frozen_owner_can_be_read_and_not_written_through_a_session() {
    let s = scene().await;
    async fn write(s: &Scene) -> Reply {
        send(
            &s.w.app,
            &s.session,
            "POST",
            "/v1/repos/alice/game/branches",
            Some(json!({"name": "feat"})),
        )
        .await
    }
    let r = send(
        &s.w.app,
        "root",
        "PUT",
        "/v1/admin/owners/alice/freeze",
        Some(json!({"reason": "abuse report"})),
    )
    .await;
    assert!(r.status.is_success(), "{}", r.code());
    let r = send(&s.w.app, &s.session, "GET", "/v1/repos/alice/game", None).await;
    assert_eq!(r.status, StatusCode::OK, "reads work");
    let r = write(&s).await;
    assert!(
        r.is(StatusCode::FORBIDDEN, "owner_frozen"),
        "{} {}",
        r.status,
        r.code()
    );
    let r = start(&s.w, "root", "alice", json!({"reason": "legal_request"})).await;
    assert_eq!(
        r.status,
        StatusCode::CREATED,
        "a frozen account can still be looked at"
    );
    let r = send(
        &s.w.app,
        &s.session,
        "PUT",
        "/v1/admin/owners/alice/freeze",
        Some(json!({"reason": "x"})),
    )
    .await;
    assert!(
        r.is(StatusCode::FORBIDDEN, "access_session_not_allowed"),
        "cannot unfreeze"
    );
}

#[tokio::test]
async fn a_session_stops_when_its_administrator_or_account_stops_being_active() {
    let s = scene().await;
    let ok = || send(&s.w.app, &s.session, "GET", "/v1/repos/alice/game", None);
    assert_eq!(ok().await.status, StatusCode::OK);
    s.w.access
        .admin_for_tests(&UserId::new("backup"))
        .await
        .unwrap();
    let r = send(
        &s.w.app,
        "backup",
        "DELETE",
        "/v1/admin/users/root/admin",
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(
        ok().await.is(StatusCode::FORBIDDEN, "access_session_ended"),
        "the administrator lost the role"
    );
    let r = send(
        &s.w.app,
        "backup",
        "PUT",
        "/v1/admin/users/root/admin",
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(ok().await.status, StatusCode::OK);
    let r = send(
        &s.w.app,
        "backup",
        "POST",
        "/v1/admin/users/alice/disable",
        Some(json!({})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(
        ok().await.status,
        StatusCode::FORBIDDEN,
        "the account is disabled"
    );
}

#[tokio::test]
async fn a_scoped_token_of_the_account_is_untouched_by_a_session() {
    let s = scene().await;
    let r = send(
        &s.w.app,
        &s.alice,
        "POST",
        "/v1/tokens",
        Some(cred::grants_body(
            "ro",
            "alice",
            &["game"],
            &[("contents", "read")],
        )),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.code());
    let scoped = r.json::<api::CreatedToken>().token;
    let before = send(&s.w.app, &scoped, "GET", "/v1/repos/acme/tools", None).await;
    assert_eq!(
        before.status,
        StatusCode::NOT_FOUND,
        "a scoped token covers its repository only"
    );
    let r = send(&s.w.app, &s.session, "GET", "/v1/repos/acme/tools", None).await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "the session has the account's reach, not the token's"
    );
    let tokens = send(&s.w.app, &s.alice, "GET", "/v1/tokens", None).await;
    assert_eq!(tokens.status, StatusCode::OK);
    send(
        &s.w.app,
        "root",
        "POST",
        &format!("/v1/admin/access-sessions/{}/end", s.id),
        None,
    )
    .await;
    let after = send(&s.w.app, &scoped, "GET", "/v1/repos/alice/game", None).await;
    assert_eq!(
        after.status,
        StatusCode::OK,
        "the token still works as before"
    );
}

/// Every route that touches how an account is secured or reached.
fn touches_security(path: &str) -> bool {
    let account = path.starts_with("/v1/me/")
        && !matches!(
            path,
            "/v1/me/locks" | "/v1/me/locks/summary" | "/v1/me/activity"
        );
    account
        || [
            "/v1/tokens",
            "/v1/keys",
            "/v1/account",
            "/v1/session",
            "/v1/oidc",
            "/v1/login",
            "/v1/register",
            "/v1/setup",
            "/v1/admin",
        ]
        .iter()
        .any(|p| path.starts_with(p))
        || ["two-factor", "passkey", "email", "password"]
            .iter()
            .any(|p| path.contains(p))
}

#[tokio::test]
async fn every_route_that_touches_account_security_refuses_a_session() {
    let s = scene().await;
    let mut walked = 0;
    let mut open = Vec::new();
    for route in pyn_server::declarations() {
        if !touches_security(route.path) {
            continue;
        }
        let label = format!("{} {}", route.method, route.path);
        if route.reach == pyn_server::Reach::Open {
            open.push(label);
            continue;
        }
        // The browser owner's own session, never the account's.
        if route.reach == pyn_server::Reach::Session {
            let r = send(&s.w.app, &s.session, "GET", route.path, None).await;
            assert_eq!(r.json::<api::SessionInfo>().user, "root", "{label}");
            continue;
        }
        let uri = route
            .path
            .split('/')
            .map(|p| if p.starts_with('{') { "alice" } else { p })
            .collect::<Vec<_>>()
            .join("/");
        let r = send(
            &s.w.app,
            &s.session,
            route.method.as_str(),
            &uri,
            Some(json!({})),
        )
        .await;
        assert!(
            r.is(StatusCode::FORBIDDEN, "access_session_not_allowed"),
            "{label}: {} {}",
            r.status,
            r.code()
        );
        walked += 1;
    }
    assert!(walked > 60, "{walked}");
    // Routes that read no identity: signing in, and leaving the session. A new one is reviewed here.
    open.sort();
    assert_eq!(
        open,
        [
            "DELETE /v1/session",
            "DELETE /v1/session/access",
            "GET /v1/oidc/authorize",
            "GET /v1/oidc/callback",
            "GET /v1/setup",
            "POST /v1/login",
            "POST /v1/password-reset",
            "POST /v1/password-reset/confirm",
            "POST /v1/register",
            "POST /v1/register/resend",
            "POST /v1/register/verify",
            "POST /v1/session",
            "POST /v1/session/passkey/begin",
            "POST /v1/session/passkey/finish",
            "POST /v1/setup",
        ]
    );
}

#[tokio::test]
async fn me_names_the_session_and_leaves_the_security_fields_out() {
    let s = scene().await;
    let me = send(&s.w.app, &s.session, "GET", "/v1/me", None).await;
    let me: Value = me.json();
    assert_eq!(me["user"], "alice");
    assert_eq!(me["admin"], false);
    assert_eq!(me["password_change_required"], false);
    for gone in ["has_password", "two_factor_required", "commit_email"] {
        assert!(me.get(gone).is_none(), "{gone}: {me}");
    }
    assert!(me["profile"].get("visibility").is_none(), "{me}");
    let acting = &me["access_session"];
    assert_eq!(acting["id"], s.id.as_str());
    assert_eq!(acting["admin"], "root");
    assert_eq!(acting["reason"], "abuse_report");
    assert!(acting["expires_at"].is_string());
    let Cred::Acting { csrf, .. } = &s.session else {
        unreachable!()
    };
    assert_eq!(acting["csrf_token"], csrf.as_str());
    let own: Value = send(&s.w.app, &s.alice, "GET", "/v1/me", None).await.json();
    assert!(own.get("access_session").is_none(), "{own}");
    assert!(own["commit_email"].is_string());
}

#[tokio::test]
async fn the_credential_is_a_cookie_only_a_web_session_can_ask_for() {
    let w = world().await;
    sign_up(&w, "alice").await;
    let body = json!({"reason": "abuse_report"});
    let token = w
        .access
        .admin_for_tests(&UserId::new("root"))
        .await
        .unwrap();
    for who in ["root", token.as_str()] {
        let uri = "/v1/admin/users/alice/access-sessions";
        let r = send(&w.app, who, "POST", uri, Some(body.clone())).await;
        assert!(
            r.is(StatusCode::FORBIDDEN, "web_session_required"),
            "{}",
            r.code()
        );
    }
    let r = start(&w, "root", "alice", body).await;
    let set = r.headers["set-cookie"].to_str().unwrap().to_string();
    assert!(set.starts_with("pyn_access_session=pyna_"), "{set}");
    for flag in ["HttpOnly", "SameSite=Lax", "Path=/"] {
        assert!(set.contains(flag), "{set}");
    }
    assert!(!String::from_utf8_lossy(&r.body).contains("pyna_"));
    let Cred::Acting { access, .. } = acting(&w, &r) else {
        unreachable!()
    };
    for uri in ["/v1/me", "/v1/repos", "/v1/me/sessions"] {
        let r = send(&w.app, &access, "GET", uri, None).await;
        assert!(
            r.is(StatusCode::UNAUTHORIZED, "unauthenticated"),
            "{uri}: {} {}",
            r.status,
            r.code()
        );
    }
}

#[tokio::test]
async fn the_cookie_works_only_beside_the_session_that_started_it() {
    let s = scene().await;
    let Cred::Acting { access, .. } = s.session.clone() else {
        unreachable!()
    };
    let (cookie, csrf) =
        s.w.access
            .session_for_tests(&UserId::new("root"))
            .await
            .unwrap();
    let elsewhere = Cred::Acting {
        cookie,
        csrf,
        access: access.clone(),
    };
    let r = send(&s.w.app, &elsewhere, "GET", "/v1/me", None).await;
    assert!(
        r.is(StatusCode::FORBIDDEN, "access_session_ended"),
        "{}",
        r.code()
    );
    let Cred::Acting { cookie, .. } = s.session.clone() else {
        unreachable!()
    };
    let no_csrf = Cred::Acting {
        cookie,
        csrf: "wrong".into(),
        access,
    };
    let r = send(&s.w.app, &no_csrf, "DELETE", "/v1/session/access", None).await;
    assert!(r.is(StatusCode::FORBIDDEN, "csrf_failed"), "{}", r.code());
}

#[tokio::test]
async fn leaving_returns_the_browser_to_its_own_session() {
    let s = scene().await;
    let r = send(&s.w.app, &s.session, "DELETE", "/v1/session/access", None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let set = r.headers["set-cookie"].to_str().unwrap();
    assert!(
        set.starts_with("pyn_access_session=;") && set.contains("Max-Age=0"),
        "{set}"
    );
    let r = send(&s.w.app, &s.session, "GET", "/v1/me", None).await;
    assert!(r.is(StatusCode::FORBIDDEN, "access_session_ended"));
    let me = send(&s.w.app, &s.w.root, "GET", "/v1/me", None).await;
    assert_eq!(me.json::<api::Account>().user, "root");
    let again = send(&s.w.app, &s.session, "DELETE", "/v1/session/access", None).await;
    assert_eq!(again.status, StatusCode::NO_CONTENT);
    let mine = send(&s.w.app, &s.alice, "GET", "/v1/me/access-sessions", None)
        .await
        .json::<Vec<api::AccessSessionInfo>>();
    assert_eq!(mine[0].state, "ended");
}

#[tokio::test]
async fn signing_out_ends_the_access_session() {
    let s = scene().await;
    let r = send(&s.w.app, &s.session, "DELETE", "/v1/session", None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let cleared = r.headers.get_all("set-cookie").iter().count();
    assert_eq!(cleared, 2);
    let listed = send(&s.w.app, "root", "GET", "/v1/admin/access-sessions", None)
        .await
        .json::<Vec<api::AccessSessionInfo>>();
    assert_eq!(listed[0].state, "ended");
    let r = send(&s.w.app, &s.session, "GET", "/v1/me", None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_web_session_ended_elsewhere_takes_the_access_session_with_it() {
    let s = scene().await;
    let r = send(&s.w.app, "root", "DELETE", "/v1/me/sessions", None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.code());
    let r = send(&s.w.app, &s.session, "GET", "/v1/me", None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        s.w.access.finish_expired_access_sessions().await.unwrap(),
        1
    );
    let ended = log(&s.w, &AuditScope::Server)
        .await
        .into_iter()
        .find(|e| e.action == AuditAction::AccessSessionEnded)
        .unwrap();
    assert!(
        ended.detail.contains("web session ended"),
        "{}",
        ended.detail
    );
}

/// The two pages of one cookie jar: the web session's token and the access session's.
fn tokens(s: &Scene) -> (String, String, String, String) {
    let Cred::Session {
        csrf: Some(own), ..
    } = &s.w.root
    else {
        unreachable!()
    };
    let Cred::Acting {
        cookie,
        csrf,
        access,
    } = &s.session
    else {
        unreachable!()
    };
    (cookie.clone(), own.clone(), access.clone(), csrf.clone())
}

async fn root_tokens(s: &Scene) -> usize {
    send(&s.w.app, &s.w.root, "GET", "/v1/tokens", None)
        .await
        .json::<Vec<api::TokenInfo>>()
        .len()
}

#[tokio::test]
async fn a_page_left_over_from_the_session_never_acts_as_the_administrator() {
    let s = scene().await;
    let (cookie, own, _, acting_token) = tokens(&s);
    assert_ne!(own, acting_token);
    let r = send(&s.w.app, &s.session, "DELETE", "/v1/session/access", None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let before = root_tokens(&s).await;
    // The browser dropped the access cookie; the stale page still sends its token.
    let stale = Cred::session(&cookie, &acting_token);
    for (method, uri) in [
        ("POST", "/v1/tokens"),
        ("DELETE", "/v1/me/sessions"),
        ("DELETE", "/v1/session"),
        ("DELETE", "/v1/session/access"),
        ("GET", "/v1/me"),
    ] {
        let r = send(&s.w.app, &stale, method, uri, Some(json!({"name": "t"}))).await;
        assert!(
            r.is(StatusCode::FORBIDDEN, "access_session_ended"),
            "{method} {uri}: {} {}",
            r.status,
            r.code()
        );
    }
    assert_eq!(root_tokens(&s).await, before);
}

#[tokio::test]
async fn a_page_from_before_the_session_cannot_write_as_the_account() {
    let s = scene().await;
    let (cookie, own, access, first_token) = tokens(&s);
    let older = Cred::Acting {
        cookie: cookie.clone(),
        csrf: own.clone(),
        access,
    };
    let uri = "/v1/repos/alice/game/branches";
    let body = json!({"name": "feat"});
    let r = send(&s.w.app, &older, "POST", uri, Some(body.clone())).await;
    assert!(r.is(StatusCode::FORBIDDEN, "csrf_failed"), "{}", r.code());

    // A token of an earlier access session does not fit a later one.
    let r = start(&s.w, "root", "alice", json!({"reason": "abuse_report"})).await;
    let Cred::Acting { access, .. } = acting(&s.w, &r) else {
        unreachable!()
    };
    let mixed = Cred::Acting {
        cookie,
        csrf: first_token,
        access,
    };
    let r = send(&s.w.app, &mixed, "POST", uri, Some(body)).await;
    assert!(
        r.is(StatusCode::FORBIDDEN, "access_session_ended"),
        "{}",
        r.code()
    );
    let branches = send(&s.w.app, &s.alice, "GET", uri, None).await;
    assert!(!String::from_utf8_lossy(&branches.body).contains("feat"));

    // Leaving only gives access up, so the web session's token is enough.
    let r = send(&s.w.app, &older, "DELETE", "/v1/session/access", None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.code());
}

#[tokio::test]
async fn signing_in_again_ends_the_access_session() {
    let s = scene().await;
    let body = json!({"username": "alice", "password": PASSWORD});
    let r = send(&s.w.app, &s.session, "POST", "/v1/session", Some(body)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.code());
    let dropped = r.headers.get_all("set-cookie").iter().any(|v| {
        v.to_str()
            .is_ok_and(|v| v.starts_with("pyn_access_session=;"))
    });
    assert!(dropped);
    let listed = send(&s.w.app, "root", "GET", "/v1/admin/access-sessions", None)
        .await
        .json::<Vec<api::AccessSessionInfo>>();
    assert_eq!(listed[0].state, "ended");
}
