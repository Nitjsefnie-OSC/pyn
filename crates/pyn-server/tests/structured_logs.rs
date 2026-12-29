//! Structured logging: JSON lines, request and operation ids, the access log, the audit lines and the secret-free rule.

use std::io::Write;
use std::sync::{Arc, Mutex};

use crate::logs;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use pyn_core::memory::{
    MemoryAccessStore, MemoryAuditStore, MemoryMetadataStore, MemoryObjectStore,
};
use pyn_core::{
    AccessConfig, AccessService, AuditAction, AuditScope, AuditStore, AuthProvider, EmailSender,
    NewAuditEvent, NullEmailSender, RegistrationMode, Repositories, Rules, SystemClock, UserId,
};
use pyn_proto as api;
use pyn_server::auth::{BearerAuth, DevHeaderAuth};
use pyn_server::metrics::{Metrics, instrument};
use pyn_server::observe::{LogConfig, LogFormat, LoggedAudit, subscriber};
use pyn_server::request_limits::RequestLimits;
use pyn_server::{AppState, router_with_log};
use serde_json::Value;
use tower::ServiceExt;

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
    type Writer = Capture;

    fn make_writer(&'a self) -> Capture {
        self.clone()
    }
}

impl Capture {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }

    fn json_lines(&self) -> Vec<Value> {
        self.text()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}")))
            .collect()
    }
}

fn capture(format: LogFormat) -> (Capture, tracing::subscriber::DefaultGuard) {
    let cap = Capture::default();
    let sub = subscriber(
        format,
        tracing_subscriber::EnvFilter::new("info"),
        cap.clone(),
    );
    (cap, logs::set_default(sub))
}

fn app(log: LogConfig) -> Router {
    let config = AccessConfig {
        registration: RegistrationMode::Open,
        require_email_verification: false,
        ..AccessConfig::default()
    };
    app_with(
        log,
        config,
        Arc::new(MemoryAuditStore::new()),
        Arc::new(NullEmailSender),
    )
}

fn app_with(
    log: LogConfig,
    config: AccessConfig,
    audit: Arc<dyn AuditStore>,
    email: Arc<dyn EmailSender>,
) -> Router {
    app_authenticating(log, config, audit, email, None)
}

fn app_authenticating(
    log: LogConfig,
    config: AccessConfig,
    audit: Arc<dyn AuditStore>,
    email: Arc<dyn EmailSender>,
    auth: Option<Arc<dyn AuthProvider>>,
) -> Router {
    let clock = Arc::new(SystemClock);
    let meta = Arc::new(MemoryMetadataStore::new());
    let objects = Arc::new(MemoryObjectStore::new());
    let access = Arc::new(
        AccessService::new(
            Arc::new(MemoryAccessStore::new()),
            clock.clone(),
            Arc::new(pyn_core::MemoryLimitEvents::new()),
        )
        .with_config(config)
        .with_email(email)
        .with_registry(meta.clone())
        .with_audit(audit.clone()),
    );
    let repos = Arc::new(Repositories::new(
        meta,
        objects.clone(),
        audit,
        access.clone(),
        clock,
        Rules::from_toml("[meta]\ndefault = \"shared\"\n").unwrap(),
    ));
    router_with_log(
        AppState {
            repos,
            objects,
            access: access.clone(),
            auth: auth.unwrap_or_else(|| Arc::new(BearerAuth { access })),
            dev_auth: Some(Arc::new(DevHeaderAuth) as Arc<dyn AuthProvider>),
            trusted_proxies: Default::default(),
            updates: None,
            storage: Default::default(),
            certificate: Default::default(),
            ready: Default::default(),
        },
        RequestLimits::default(),
        log,
    )
}

async fn get(app: &Router, uri: &str, headers: &[(&str, &str)]) -> axum::response::Response {
    let mut req = Request::builder().method("GET").uri(uri);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    app.clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

fn access_lines(cap: &Capture) -> Vec<Value> {
    cap.json_lines()
        .into_iter()
        .filter(|l| l["target"] == "access")
        .collect()
}

#[tokio::test]
async fn access_line_carries_the_contract_fields() {
    let (cap, _guard) = capture(LogFormat::Json);
    let app = app(LogConfig::default());
    let res = get(
        &app,
        "/v1/repos/alice/demo/audit",
        &[(api::DEV_USER_HEADER, "alice")],
    )
    .await;
    let id = res.headers()["x-request-id"].to_str().unwrap().to_string();
    let lines = access_lines(&cap);
    assert_eq!(lines.len(), 1);
    let line = &lines[0];
    for key in ["timestamp", "level", "target", "message"] {
        assert!(line.get(key).is_some(), "missing {key}: {line}");
    }
    assert_eq!(line["level"], "INFO");
    assert_eq!(line["message"], "request");
    assert_eq!(line["request_id"], id);
    assert_eq!(line["span"]["request_id"], id);
    let operation = res.headers()["x-operation-id"].to_str().unwrap();
    assert_eq!(line["operation_id"], operation);
    assert_eq!(line["span"]["operation_id"], operation);
    assert_eq!(line["method"], "GET");
    assert_eq!(line["route"], "/v1/repos/{owner}/{name}/audit");
    assert_eq!(line["status"], res.status().as_u16());
    assert!(line["latency_ms"].is_u64());
    assert!(line["response_bytes"].is_u64());
    assert_eq!(line["account"], "alice");
    assert_eq!(line["repo"], "alice/demo");
    assert!(line.get("client_ip").is_none() && line.get("user_agent").is_none());
    assert!(!cap.text().contains("/v1/repos/alice/demo/audit"));
}

#[tokio::test]
async fn request_id_round_trip() {
    let (cap, _guard) = capture(LogFormat::Json);
    let app = app(LogConfig::default());

    let res = get(&app, "/nowhere", &[("x-request-id", "trace-42.abc")]).await;
    assert_eq!(res.headers()["x-request-id"], "trace-42.abc");

    let res = get(&app, "/nowhere", &[]).await;
    let generated = res.headers()["x-request-id"].to_str().unwrap();
    assert_eq!(generated.len(), 32);
    assert!(generated.bytes().all(|b| b.is_ascii_hexdigit()));

    for bad in ["has space", &"x".repeat(129)] {
        let res = get(&app, "/nowhere", &[("x-request-id", bad)]).await;
        let replaced = res.headers()["x-request-id"].to_str().unwrap();
        assert_ne!(replaced, bad);
        assert_eq!(replaced.len(), 32);
    }

    let ids: Vec<_> = access_lines(&cap)
        .iter()
        .map(|l| l["request_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ids[0], "trace-42.abc");
    assert_eq!(ids[1], generated);
    assert_eq!(ids.len(), 4);
}

#[tokio::test]
async fn operation_id_round_trip() {
    let (cap, _guard) = capture(LogFormat::Json);
    let app = app(LogConfig::default());

    let res = get(&app, "/nowhere", &[("x-operation-id", "op-7")]).await;
    assert_eq!(res.headers()["x-operation-id"], "op-7");
    assert_ne!(res.headers()["x-request-id"], "op-7");

    for sent in [None, Some("has space"), Some(&*"x".repeat(129))] {
        let headers: Vec<_> = sent.map(|v| ("x-operation-id", v)).into_iter().collect();
        let res = get(&app, "/nowhere", &headers).await;
        let generated = res.headers()["x-operation-id"].to_str().unwrap();
        assert_eq!(generated.len(), 36, "{generated}");
    }
    assert_eq!(access_lines(&cap)[0]["operation_id"], "op-7");
}

#[tokio::test]
async fn audit_entries_are_found_by_the_ids_of_the_request_that_wrote_them() {
    let app = app(LogConfig::default());
    let alice = (api::DEV_USER_HEADER, "alice");
    let res = app
        .clone()
        .oneshot(
            Request::post("/v1/repos")
                .header("content-type", "application/json")
                .header(alice.0, alice.1)
                .header("x-operation-id", "op-create")
                .body(Body::from(r#"{"name":"demo"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let request = res.headers()["x-request-id"].to_str().unwrap().to_string();

    let entries = async |query: &str| {
        let res = get(
            &app,
            &format!("/v1/repos/alice/demo/audit{query}"),
            &[alice],
        )
        .await;
        let status = res.status();
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        (status, body["entries"].as_array().cloned(), body)
    };
    let (_, found, _) = entries("?operation_id=op-create").await;
    let found = found.unwrap();
    assert!(!found.is_empty());
    assert!(found.iter().all(|e| e["request_id"] == request.as_str()));
    let (_, by_request, _) = entries(&format!("?request_id={request}")).await;
    assert_eq!(by_request.unwrap().len(), found.len());
    let (_, none, _) = entries("?operation_id=other").await;
    assert!(none.unwrap().is_empty());
    let (status, _, body) = entries("?operation_id=has%20space").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "invalid_request");
}

#[tokio::test]
async fn unmatched_route_logs_a_fixed_template() {
    let (cap, _guard) = capture(LogFormat::Json);
    let app = app(LogConfig::default());
    let res = get(&app, "/no/such/thing-9", &[]).await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let lines = access_lines(&cap);
    assert_eq!(lines[0]["route"], "unmatched");
    assert!(!cap.text().contains("thing-9"));
}

#[tokio::test]
async fn secrets_never_reach_the_log() {
    let (cap, _guard) = capture(LogFormat::Json);
    let app = app(LogConfig {
        outbound_ids: true,
        access: true,
        client: false,
    });
    let req = Request::builder()
        .method("POST")
        .uri("/v1/repos/alice/demo/merge?api_key=QUERYSECRET")
        .header("authorization", "Bearer pyn_TOKENSECRET")
        .header("cookie", "pyn_session=COOKIESECRET")
        .header("user-agent", "UASECRET")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"email":"BODYSECRET@example.com"}"#))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert!(res.status().is_client_error());
    let out = cap.text();
    assert!(!out.is_empty());
    for secret in [
        "QUERYSECRET",
        "TOKENSECRET",
        "COOKIESECRET",
        "UASECRET",
        "BODYSECRET",
        "example.com",
    ] {
        assert!(!out.contains(secret), "{secret} leaked: {out}");
    }
}

#[tokio::test]
async fn client_details_are_opt_in() {
    let (cap, _guard) = capture(LogFormat::Json);
    let app = app(LogConfig {
        outbound_ids: true,
        access: true,
        client: true,
    });
    let mut req = Request::builder()
        .uri("/nowhere")
        .header("user-agent", "pyn-test/1.0")
        .body(Body::empty())
        .unwrap();
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
            [203, 0, 113, 9],
            4000,
        ))));
    app.clone().oneshot(req).await.unwrap();
    let line = &access_lines(&cap)[0];
    assert_eq!(line["client_ip"], "203.0.113.9");
    assert_eq!(line["user_agent"], "pyn-test/1.0");
}

#[tokio::test]
async fn access_log_can_be_turned_off() {
    let (cap, _guard) = capture(LogFormat::Json);
    let app = app(LogConfig {
        outbound_ids: true,
        access: false,
        client: false,
    });
    let res = get(&app, "/healthz", &[]).await;
    assert!(res.headers().contains_key("x-request-id"));
    assert!(cap.text().is_empty());
}

#[tokio::test]
async fn text_is_the_default_format() {
    assert_eq!(LogFormat::default(), LogFormat::Text);
    let (cap, _guard) = capture(LogFormat::default());
    let app = app(LogConfig::default());
    get(&app, "/nowhere", &[]).await;
    let mut out = cap.text();
    while let Some(start) = out.find('\x1b') {
        let end = start + out[start..].find('m').unwrap() + 1;
        out.replace_range(start..end, "");
    }
    assert!(
        out.contains("request_id=") && out.contains("route=\"unmatched\""),
        "{out}"
    );
    assert!(serde_json::from_str::<Value>(out.lines().next().unwrap()).is_err());
}

#[tokio::test]
async fn audit_lines_name_the_event_without_its_detail() {
    let (cap, _guard) = capture(LogFormat::Json);
    let store = LoggedAudit(Arc::new(MemoryAuditStore::new()));
    assert!(
        store.inner().is_some(),
        "a store that keeps its own log is found behind it"
    );
    store
        .record(
            &AuditScope::Server,
            NewAuditEvent {
                at: chrono::Utc::now(),
                actor: UserId::new("root"),
                action: AuditAction::Checkout,
                path: None,
                detail: "secret@example.com".into(),
                acting_admin: None,
                times: Default::default(),
            },
        )
        .await
        .unwrap();
    let lines = cap.json_lines();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["target"], "audit");
    assert_eq!(lines[0]["actor"], "root");
    assert_eq!(lines[0]["action"], "checkout");
    assert!(lines[0].get("acting_admin").is_none(), "{}", lines[0]);
    assert!(!cap.text().contains("example.com"));
}

#[tokio::test]
async fn agent_token_events_leave_no_audit_line() {
    let (cap, _guard) = capture(LogFormat::Json);
    let store = LoggedAudit(Arc::new(MemoryAuditStore::new()));
    let event = |action| NewAuditEvent {
        at: chrono::Utc::now(),
        actor: UserId::new("alice"),
        action,
        path: None,
        detail: String::new(),
        acting_admin: None,
        times: Default::default(),
    };
    let scope = AuditScope::Account(pyn_core::AccountId::new("acc-1"));
    store
        .record_all(
            &scope,
            vec![
                event(AuditAction::TokenCreated),
                event(AuditAction::TokenRevoked),
            ],
        )
        .await
        .unwrap();
    assert!(cap.json_lines().is_empty(), "{}", cap.text());
    let listed = store
        .list(
            &scope,
            &pyn_core::AuditQuery {
                limit: 10,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(listed.len(), 2);
    store
        .record(&scope, event(AuditAction::AccountRenamed))
        .await
        .unwrap();
    assert_eq!(cap.json_lines().len(), 1);
}

#[tokio::test]
async fn an_audit_line_names_the_acting_administrator() {
    let (cap, _guard) = capture(LogFormat::Json);
    let store = LoggedAudit(Arc::new(MemoryAuditStore::new()));
    store
        .record(
            &AuditScope::Server,
            NewAuditEvent {
                at: chrono::Utc::now(),
                actor: UserId::new("alice"),
                acting_admin: Some(UserId::new("root")),
                action: AuditAction::Checkout,
                path: None,
                detail: String::new(),
                times: Default::default(),
            },
        )
        .await
        .unwrap();
    let lines = cap.json_lines();
    assert_eq!(lines[0]["actor"], "alice");
    assert_eq!(lines[0]["acting_admin"], "root");
}

#[tokio::test]
async fn health_checks_are_not_logged_but_other_requests_are() {
    for format in [LogFormat::Json, LogFormat::Text] {
        let (cap, _guard) = capture(format);
        let app = app(LogConfig::default());
        let res = get(&app, "/healthz", &[]).await;
        assert!(res.headers().contains_key("x-request-id"));
        assert!(cap.text().is_empty(), "{}", cap.text());
        get(&app, "/nowhere", &[]).await;
        let out = cap.text();
        assert_eq!(out.lines().count(), 1, "{out}");
        assert!(
            out.contains("unmatched") && !out.contains("/healthz"),
            "{out}"
        );
    }
}

/// Records until `broken` is set, then fails every write as a storage fault would.
struct FlakyAudit {
    inner: MemoryAuditStore,
    broken: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl AuditStore for FlakyAudit {
    fn inner(&self) -> Option<&dyn AuditStore> {
        None
    }

    async fn record(&self, scope: &AuditScope, event: NewAuditEvent) -> pyn_core::Result<()> {
        if self.broken.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(pyn_core::PynError::Storage("audit store is down".into()));
        }
        self.inner.record(scope, event).await
    }

    async fn list(
        &self,
        scope: &AuditScope,
        query: &pyn_core::AuditQuery,
    ) -> pyn_core::Result<Vec<pyn_core::AuditEvent>> {
        self.inner.list(scope, query).await
    }

    async fn list_across(
        &self,
        scopes: &[AuditScope],
        query: &pyn_core::AuditQuery,
    ) -> pyn_core::Result<Vec<(AuditScope, pyn_core::AuditEvent)>> {
        self.inner.list_across(scopes, query).await
    }

    async fn actor_appears(&self, actor: &UserId) -> pyn_core::Result<bool> {
        self.inner.actor_appears(actor).await
    }
}

async fn post_json(app: &Router, uri: &str, body: Value) -> axum::response::Response {
    let req = Request::post(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    app.clone().oneshot(req).await.unwrap()
}

fn link_token(mail: &pyn_core::MemoryEmailSender, marker: &str) -> String {
    let body = mail.sent().last().expect("a message").body.clone();
    let (_, rest) = body.split_once(marker).expect("a link");
    rest.split_whitespace().next().unwrap().to_string()
}

#[tokio::test]
async fn a_failed_password_reset_logs_no_token_from_the_body() {
    const NEW_PASSWORD: &str = "a brand new passphrase";
    let (cap, _guard) = capture(LogFormat::Json);
    let audit = Arc::new(FlakyAudit {
        inner: MemoryAuditStore::new(),
        broken: Default::default(),
    });
    let mail = Arc::new(pyn_core::MemoryEmailSender::new());
    let app = app_with(
        LogConfig::default(),
        AccessConfig {
            registration: RegistrationMode::Open,
            public_url: "https://pyn.example".into(),
            ..AccessConfig::default()
        },
        audit.clone(),
        mail.clone(),
    );
    let register = post_json(
        &app,
        "/v1/register",
        serde_json::json!({"username": "alice", "password": "correct horse battery", "email": "alice@example.org"}),
    )
    .await;
    assert!(register.status().is_success());
    let verify = post_json(
        &app,
        "/v1/register/verify",
        serde_json::json!({"token": link_token(&mail, "verify-email?token=")}),
    )
    .await;
    assert!(verify.status().is_success());
    let asked = post_json(
        &app,
        "/v1/password-reset",
        serde_json::json!({"account": "alice"}),
    )
    .await;
    assert_eq!(asked.status(), StatusCode::ACCEPTED);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !mail
            .sent()
            .last()
            .is_some_and(|m| m.body.contains("reset-password?token="))
        {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the reset message was sent");
    let token = link_token(&mail, "reset-password?token=");

    audit
        .broken
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let res = post_json(
        &app,
        "/v1/password-reset/confirm",
        serde_json::json!({"token": token, "new": NEW_PASSWORD}),
    )
    .await;
    assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let error_body = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    let error_body = String::from_utf8_lossy(&error_body).into_owned();
    assert!(
        !error_body.contains(&token) && !error_body.contains(NEW_PASSWORD),
        "a secret came back in the error body"
    );
    let malformed = post_json(
        &app,
        "/v1/password-reset/confirm",
        serde_json::json!({"token": token}),
    )
    .await;
    assert_eq!(malformed.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let malformed_body = axum::body::to_bytes(malformed.into_body(), usize::MAX)
        .await
        .unwrap();
    let malformed_body = String::from_utf8_lossy(&malformed_body);
    assert!(!malformed_body.contains(&token) && !malformed_body.contains(NEW_PASSWORD));
    audit
        .broken
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let before = mail.sent().len();
    let asked = post_json(
        &app,
        "/v1/password-reset",
        serde_json::json!({"account": "alice"}),
    )
    .await;
    assert_eq!(asked.status(), StatusCode::ACCEPTED);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while mail.sent().len() == before {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the second reset message was sent");
    let second = link_token(&mail, "reset-password?token=");
    let done = post_json(
        &app,
        "/v1/password-reset/confirm",
        serde_json::json!({"token": second, "new": NEW_PASSWORD}),
    )
    .await;
    assert!(done.status().is_success(), "{}", done.status());
    let events = audit
        .list(
            &AuditScope::Server,
            &pyn_core::AuditQuery {
                limit: 50,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.action.known() == Some(pyn_core::AuditAction::PasswordReset)),
        "no password_reset event was stored"
    );
    let dump = format!("{events:?}");
    assert!(
        !dump.contains(&token) && !dump.contains(&second) && !dump.contains(NEW_PASSWORD),
        "a secret reached an audit entry"
    );
    let failed: Vec<_> = cap
        .json_lines()
        .into_iter()
        .filter(|l| l["message"] == "request failed")
        .collect();
    assert_eq!(failed.len(), 1, "{}", cap.text());
    assert_eq!(failed[0]["path"], "/v1/password-reset/confirm");
    let text = cap.text();
    assert!(
        !text.contains(&token) && !text.contains(&second) && !text.contains(NEW_PASSWORD),
        "a secret reached the log"
    );
}

struct PanickingAuth;

#[async_trait::async_trait]
impl AuthProvider for PanickingAuth {
    async fn authenticate(
        &self,
        _credential: &str,
        _source: Option<std::net::IpAddr>,
    ) -> pyn_core::Result<pyn_core::Identity> {
        panic!("provider fell over")
    }
}

#[tokio::test]
async fn a_panic_answers_500_and_logs_in_the_request_span() {
    let (cap, _guard) = capture(LogFormat::Json);
    let app = app_authenticating(
        LogConfig::default(),
        AccessConfig::default(),
        Arc::new(MemoryAuditStore::new()),
        Arc::new(NullEmailSender),
        Some(Arc::new(PanickingAuth)),
    );
    let metrics = Arc::new(Metrics::default());
    let app = instrument(app, metrics.clone());
    let res = get(
        &app,
        "/v1/repos/alice/demo/audit",
        &[("authorization", "Bearer x"), ("x-request-id", "boom-1")],
    )
    .await;
    assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: api::ErrorBody = serde_json::from_slice(&body).unwrap();
    assert_eq!(body.code, "internal");
    assert_eq!(body.request_id.as_deref(), Some("boom-1"));
    assert!(!body.message.contains("provider"));

    let lines = cap.json_lines();
    let panic = lines
        .iter()
        .find(|l| l["message"] == "request handler panicked")
        .unwrap();
    assert_eq!(panic["level"], "ERROR");
    assert_eq!(panic["detail"], "provider fell over");
    assert_eq!(panic["span"]["request_id"], "boom-1");
    let access = access_lines(&cap);
    assert_eq!(access[0]["status"], 500);
    assert_eq!(access[0]["route"], "/v1/repos/{owner}/{name}/audit");
    assert!(metrics.render().unwrap().contains(
        "pyn_http_requests_total{method=\"GET\",route=\"/v1/repos/{owner}/{name}/audit\",status=\"500\"} 1"
    ));
}

#[tokio::test]
async fn an_error_body_carries_the_request_id() {
    let app = app(LogConfig::default());
    let res = get(
        &app,
        "/v1/repos/alice/demo/audit",
        &[("x-request-id", "trace-7")],
    )
    .await;
    assert!(res.status().is_client_error());
    let body = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: api::ErrorBody = serde_json::from_slice(&body).unwrap();
    assert_eq!(body.request_id.as_deref(), Some("trace-7"));
}
