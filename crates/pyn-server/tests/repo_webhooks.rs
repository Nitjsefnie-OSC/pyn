//! Webhooks owned by a repository (decision #2050): who manages them, which events reach them, and that the
//! server's own webhooks no longer receive repository events.

use crate::cred;
use cred::{Cred, WithCred};
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::Duration;
use http_body_util::BodyExt;
use pyn_core::memory::{
    MemoryAccessStore, MemoryAuditStore, MemoryMetadataStore, MemoryObjectStore, MemoryWebhookStore,
};
use pyn_core::{
    AccessConfig, AccessService, AuthProvider, RegistrationMode, Repositories, Rules, SecretKey,
    SystemClock, UserId, WebhookSettings, WebhookStore,
};
use pyn_proto as api;
use pyn_server::auth::{BearerAuth, DevHeaderAuth};
use pyn_server::events::WebhookLimitEvents;
use pyn_server::{AppState, router};
use serde_json::{Value, json};
use tower::ServiceExt;

const PASSWORD: &str = "correct horse battery";

pub(crate) struct World {
    pub(crate) app: Router,
    pub(crate) hooks: Arc<MemoryWebhookStore>,
    pub(crate) repos: Arc<Repositories>,
    pub(crate) access: Arc<AccessService>,
}

pub(crate) async fn world(caps: (u64, u64)) -> World {
    let clock = Arc::new(SystemClock);
    let hooks = Arc::new(MemoryWebhookStore::new());
    let meta = Arc::new(MemoryMetadataStore::new().with_outbox(hooks.clone()));
    let store = Arc::new(MemoryAccessStore::new().with_outbox(hooks.clone()));
    let audit = Arc::new(MemoryAuditStore::new());
    let objects = Arc::new(MemoryObjectStore::new());
    let access = Arc::new(
        AccessService::new(
            store,
            clock.clone(),
            Arc::new(WebhookLimitEvents::new(
                hooks.clone(),
                "https://pyn.example".into(),
            )),
        )
        .with_config(AccessConfig {
            registration: RegistrationMode::Open,
            require_email_verification: false,
            ..AccessConfig::default()
        })
        .with_registry(meta.clone())
        .with_audit(audit.clone())
        .with_webhooks(
            hooks.clone(),
            WebhookSettings {
                secret_key: Some(SecretKey::from_hex(&"5a".repeat(32)).unwrap()),
                ..Default::default()
            },
        )
        .with_webhook_caps(caps.0, caps.1),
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
    let app = router(AppState {
        repos: repos.clone(),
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
        hooks,
        repos,
        access,
    }
}

pub(crate) struct Reply {
    pub(crate) status: StatusCode,
    pub(crate) body: Vec<u8>,
}

impl Reply {
    pub(crate) fn json<T: serde::de::DeserializeOwned>(&self) -> T {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&self.body)))
    }

    pub(crate) fn is(&self, status: StatusCode, code: &str) -> bool {
        self.status == status && self.json::<api::ErrorBody>().code == code
    }
}

pub(crate) async fn send(
    app: &Router,
    who: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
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

pub(crate) async fn token_for(app: &Router, name: &str) -> String {
    let body = json!({"username": name, "password": PASSWORD});
    let r = send(app, "root", "POST", "/v1/register", Some(body.clone())).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let r = send(app, "root", "POST", "/v1/login", Some(body)).await;
    r.json::<api::CreatedToken>().token
}

pub(crate) fn identity(name: &str) -> pyn_core::Identity {
    pyn_core::Identity {
        user: UserId::new(name),
        credential: pyn_core::Credential::Session,
    }
}

async fn repo(app: &Router, who: &str, name: &str) {
    let body = json!({"name": name, "visibility": "private"});
    let r = send(app, who, "POST", "/v1/repos", Some(body)).await;
    assert_eq!(r.status, StatusCode::CREATED);
}

async fn hook(app: &Router, who: &str, repo: &str, types: &[&str]) -> api::CreatedWebhook {
    let body = json!({"name": "ci", "url": "https://example.com/hook", "event_types": types});
    let r = send(
        app,
        who,
        "POST",
        &format!("/v1/repos/{repo}/webhooks"),
        Some(body),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    r.json()
}

pub(crate) async fn deliveries(app: &Router, who: &str, uri: &str) -> Vec<api::WebhookDelivery> {
    let r = send(app, who, "GET", uri, None).await;
    assert_eq!(r.status, StatusCode::OK);
    r.json::<api::WebhookDeliveryPage>().deliveries
}

#[tokio::test]
async fn a_repository_administrator_manages_webhooks_and_sees_each_secret_once() {
    let w = world((20, 200)).await;
    let alice = token_for(&w.app, "alice").await;
    repo(&w.app, &alice, "game").await;

    let made = hook(&w.app, &alice, "alice/game", &["lock.acquired"]).await;
    assert!(made.secret.starts_with("whsec_") && made.secret.len() == 6 + 64);
    assert_eq!(made.webhook.created_by, "alice");
    let id = made.webhook.id;
    let base = format!("/v1/repos/alice/game/webhooks/{id}");

    for (method, uri) in [
        ("GET", "/v1/repos/alice/game/webhooks".to_string()),
        ("GET", base.clone()),
    ] {
        let r = send(&w.app, &alice, method, &uri, None).await;
        assert_eq!(r.status, StatusCode::OK);
        assert!(!String::from_utf8_lossy(&r.body).contains(&made.secret));
    }

    let r = send(
        &w.app,
        &alice,
        "PATCH",
        &base,
        Some(json!({"name": "renamed", "event_types": []})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json::<api::Webhook>().name, "renamed");
    let r = send(&w.app, &alice, "PATCH", &base, Some(json!({}))).await;
    assert!(r.is(StatusCode::BAD_REQUEST, "invalid_request"));

    let r = send(&w.app, &alice, "POST", &format!("{base}/secrets"), None).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let rotated = r.json::<api::RotatedWebhookSecret>();
    assert_ne!(rotated.secret, made.secret);
    let r = send(&w.app, &alice, "POST", &format!("{base}/secrets"), None).await;
    assert!(r.is(StatusCode::CONFLICT, "webhook_secret_limit"));
    let first = made.webhook.secrets[0].id;
    let r = send(
        &w.app,
        &alice,
        "DELETE",
        &format!("{base}/secrets/{first}"),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let r = send(
        &w.app,
        &alice,
        "DELETE",
        &format!("{base}/secrets/{}", rotated.secret_id),
        None,
    )
    .await;
    assert!(r.is(StatusCode::CONFLICT, "webhook_last_secret"));

    let r = send(&w.app, &alice, "DELETE", &base, None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let r = send(&w.app, &alice, "GET", &base, None).await;
    assert!(r.is(StatusCode::NOT_FOUND, "webhook_not_found"));

    let audit = send(&w.app, &alice, "GET", "/v1/repos/alice/game/audit", None).await;
    let text = String::from_utf8_lossy(&audit.body).to_string();
    for action in [
        "webhook_created",
        "webhook_updated",
        "webhook_secret_rotated",
        "webhook_deleted",
    ] {
        assert!(
            text.contains(action),
            "{action} in the repository audit log"
        );
    }
    assert!(!text.contains(&made.secret) && !text.contains(&rotated.secret));
}

#[tokio::test]
async fn only_those_who_administer_the_repository_reach_its_webhooks() {
    let w = world((20, 200)).await;
    let (alice, bob, carol) = (
        token_for(&w.app, "alice").await,
        token_for(&w.app, "bob").await,
        token_for(&w.app, "carol").await,
    );
    repo(&w.app, &alice, "game").await;
    let made = hook(&w.app, &alice, "alice/game", &[]).await;
    let r = send(
        &w.app,
        &alice,
        "PUT",
        "/v1/repos/alice/game/members/bob",
        Some(json!({"role": "writer"})),
    )
    .await;
    assert!(r.status.is_success());

    let list = "/v1/repos/alice/game/webhooks";
    let one = format!("{list}/{}", made.webhook.id);
    for (method, uri) in [
        ("GET", list.to_string()),
        ("GET", one.clone()),
        ("POST", format!("{one}/ping")),
    ] {
        let r = send(&w.app, &bob, method, &uri, None).await;
        assert!(r.is(StatusCode::FORBIDDEN, "forbidden"), "{method} {uri}");
        let r = send(&w.app, &carol, method, &uri, None).await;
        assert!(
            r.is(StatusCode::NOT_FOUND, "repo_not_found"),
            "{method} {uri}"
        );
        let r = send(&w.app, "", method, &uri, None).await;
        assert!(!r.status.is_success(), "{method} {uri}");
    }
    let body = json!({"name": "x", "url": "https://example.com/"});
    let r = send(&w.app, &bob, "POST", list, Some(body)).await;
    assert!(r.is(StatusCode::FORBIDDEN, "forbidden"));
}

#[tokio::test]
async fn a_webhook_belongs_to_one_scope_and_one_repository() {
    let w = world((20, 200)).await;
    let alice = token_for(&w.app, "alice").await;
    repo(&w.app, &alice, "game").await;
    repo(&w.app, &alice, "other").await;
    let made = hook(&w.app, &alice, "alice/game", &[]).await;
    let id = made.webhook.id;

    let r = send(
        &w.app,
        &alice,
        "GET",
        &format!("/v1/repos/alice/other/webhooks/{id}"),
        None,
    )
    .await;
    assert!(r.is(StatusCode::NOT_FOUND, "webhook_not_found"));
    let r = send(
        &w.app,
        "root",
        "GET",
        &format!("/v1/admin/webhooks/{id}"),
        None,
    )
    .await;
    assert!(r.is(StatusCode::NOT_FOUND, "webhook_not_found"));
    let r = send(&w.app, "root", "GET", "/v1/admin/webhooks", None).await;
    assert!(r.json::<Vec<api::Webhook>>().is_empty());

    let server_body =
        json!({"name": "s", "url": "https://example.com/", "event_types": ["lock.acquired"]});
    let r = send(
        &w.app,
        "root",
        "POST",
        "/v1/admin/webhooks",
        Some(server_body),
    )
    .await;
    assert!(r.is(StatusCode::BAD_REQUEST, "invalid_request"));
    assert!(String::from_utf8_lossy(&r.body).contains("repository event"));

    for bad in ["repository.created", "nope.nothing"] {
        let body = json!({"name": "r", "url": "https://example.com/", "event_types": [bad]});
        let r = send(
            &w.app,
            &alice,
            "POST",
            "/v1/repos/alice/game/webhooks",
            Some(body),
        )
        .await;
        assert!(r.is(StatusCode::BAD_REQUEST, "invalid_request"), "{bad}");
    }
    let r = send(
        &w.app,
        &alice,
        "GET",
        "/v1/repos/alice/game/webhooks/event-types",
        None,
    )
    .await;
    let types: Vec<String> = r
        .json::<Vec<api::WebhookEventTypeInfo>>()
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert_eq!(
        types,
        api::event_types_of(api::EventScope::Repository).collect::<Vec<_>>()
    );
    assert!(types.contains(&"lock.forced".to_string()));
}

#[tokio::test]
async fn lock_events_reach_the_repository_webhook_and_not_the_server_or_another_repository() {
    let w = world((20, 200)).await;
    let server_body = json!({"name": "all", "url": "https://example.com/all"});
    let r = send(
        &w.app,
        "root",
        "POST",
        "/v1/admin/webhooks",
        Some(server_body),
    )
    .await;
    let on_server = r.json::<api::CreatedWebhook>();
    let alice = token_for(&w.app, "alice").await;
    repo(&w.app, &alice, "game").await;
    repo(&w.app, &alice, "other").await;
    let on_game = hook(
        &w.app,
        &alice,
        "alice/game",
        &["lock.acquired", "lock.released"],
    )
    .await;
    let on_other = hook(&w.app, &alice, "alice/other", &[]).await;

    let checkout = json!({"path": "Content/a.umap"});
    let r = send(
        &w.app,
        &alice,
        "POST",
        "/v1/repos/alice/game/checkout",
        Some(checkout.clone()),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let r = send(
        &w.app,
        &alice,
        "POST",
        "/v1/repos/alice/game/release",
        Some(checkout),
    )
    .await;
    assert!(r.status.is_success());

    let game = deliveries(
        &w.app,
        &alice,
        &format!(
            "/v1/repos/alice/game/webhooks/{}/deliveries",
            on_game.webhook.id
        ),
    )
    .await;
    assert_eq!(game.len(), 2);
    let other = deliveries(
        &w.app,
        &alice,
        &format!(
            "/v1/repos/alice/other/webhooks/{}/deliveries",
            on_other.webhook.id
        ),
    )
    .await;
    assert!(other.is_empty());
    let server = deliveries(
        &w.app,
        "root",
        &format!("/v1/admin/webhooks/{}/deliveries", on_server.webhook.id),
    )
    .await;
    assert!(
        !server.is_empty(),
        "the server's webhook still hears lifecycle events"
    );

    let due = w
        .hooks
        .claim_due(
            100,
            Duration::minutes(1),
            chrono::Utc::now() + Duration::hours(1),
        )
        .await
        .unwrap();
    for d in &due {
        let event: api::Event = serde_json::from_str(&d.event.payload).unwrap();
        if d.subscription.id == on_game.webhook.id {
            assert!(
                matches!(&event.data, api::EventData::LockAcquired(l) if l.path == "Content/a.umap" && l.holder.as_deref() == Some("alice"))
                    || matches!(&event.data, api::EventData::LockReleased(_))
            );
        } else {
            assert!(
                !event.event_type.starts_with("lock."),
                "{} reached {}",
                event.event_type,
                d.subscription.id
            );
        }
    }
}

#[tokio::test]
async fn a_ping_goes_to_one_webhook_and_a_delivery_can_be_sent_again() {
    let w = world((20, 200)).await;
    let alice = token_for(&w.app, "alice").await;
    repo(&w.app, &alice, "game").await;
    let one = hook(&w.app, &alice, "alice/game", &["lock.forced"]).await;
    let two = hook(&w.app, &alice, "alice/game", &["lock.forced"]).await;
    let base = |id: i64| format!("/v1/repos/alice/game/webhooks/{id}");

    let r = send(
        &w.app,
        &alice,
        "POST",
        &format!("{}/ping", base(one.webhook.id)),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    let sent = r.json::<api::WebhookDelivery>();
    assert_eq!(sent.status, api::WebhookDeliveryStatus::Pending);
    assert_eq!(
        deliveries(
            &w.app,
            &alice,
            &format!("{}/deliveries", base(one.webhook.id))
        )
        .await
        .len(),
        1
    );
    assert!(
        deliveries(
            &w.app,
            &alice,
            &format!("{}/deliveries", base(two.webhook.id))
        )
        .await
        .is_empty()
    );

    let due = w
        .hooks
        .claim_due(
            10,
            Duration::minutes(1),
            chrono::Utc::now() + Duration::hours(1),
        )
        .await
        .unwrap();
    let event: api::Event = serde_json::from_str(&due[0].event.payload).unwrap();
    assert_eq!(event.event_type, "ping");
    assert!(
        matches!(event.data, api::EventData::Ping(p) if p.webhook_id == one.webhook.id && p.repo.as_deref() == Some("game") && p.actor == "alice")
    );

    let r = send(
        &w.app,
        &alice,
        "POST",
        &format!("{}/deliveries/{}/redeliver", base(one.webhook.id), sent.id),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json::<api::WebhookDelivery>().id, sent.id);
    let r = send(
        &w.app,
        &alice,
        "POST",
        &format!("{}/deliveries/{}/redeliver", base(two.webhook.id), sent.id),
        None,
    )
    .await;
    assert!(r.is(StatusCode::NOT_FOUND, "webhook_delivery_not_found"));

    send(
        &w.app,
        &alice,
        "PATCH",
        &base(two.webhook.id),
        Some(json!({"enabled": false})),
    )
    .await;
    let r = send(
        &w.app,
        &alice,
        "POST",
        &format!("{}/ping", base(two.webhook.id)),
        None,
    )
    .await;
    assert!(r.is(StatusCode::CONFLICT, "webhook_disabled"));
    let r = send(
        &w.app,
        &alice,
        "POST",
        &format!("{}/ping", base(9999)),
        None,
    )
    .await;
    assert!(r.is(StatusCode::NOT_FOUND, "webhook_not_found"));
}

#[tokio::test]
async fn the_caps_on_a_repository_and_on_an_owner_refuse_another_webhook() {
    let w = world((2, 3)).await;
    let alice = token_for(&w.app, "alice").await;
    repo(&w.app, &alice, "game").await;
    repo(&w.app, &alice, "other").await;
    hook(&w.app, &alice, "alice/game", &[]).await;
    hook(&w.app, &alice, "alice/game", &[]).await;
    let body = json!({"name": "x", "url": "https://example.com/"});
    let r = send(
        &w.app,
        &alice,
        "POST",
        "/v1/repos/alice/game/webhooks",
        Some(body.clone()),
    )
    .await;
    assert!(r.is(StatusCode::CONFLICT, "webhook_limit_reached"));
    hook(&w.app, &alice, "alice/other", &[]).await;
    let r = send(
        &w.app,
        &alice,
        "POST",
        "/v1/repos/alice/other/webhooks",
        Some(body),
    )
    .await;
    assert!(
        r.is(StatusCode::CONFLICT, "webhook_limit_reached"),
        "the owner's cap of 3 is reached"
    );

    let r = send(&w.app, &alice, "DELETE", "/v1/repos/alice/game", None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let r = send(
        &w.app,
        &alice,
        "GET",
        "/v1/repos/alice/other/webhooks",
        None,
    )
    .await;
    assert_eq!(r.json::<Vec<api::Webhook>>().len(), 1);
}

#[tokio::test]
async fn branch_moves_policy_and_membership_carry_their_facts() {
    let w = world((20, 200)).await;
    let alice = token_for(&w.app, "alice").await;
    token_for(&w.app, "bob").await;
    repo(&w.app, &alice, "game").await;
    let made = hook(&w.app, &alice, "alice/game", &[]).await;

    let open = w.repos.open("alice", "game").await.unwrap();
    let admin = w
        .access
        .principal(&open.record.id, &UserId::new("alice"))
        .await
        .unwrap();
    let put = async |path: &str, text: &str, base: Option<pyn_core::RevisionId>| {
        let content = open
            .service
            .upload_blob(text.as_bytes().to_vec())
            .await
            .unwrap();
        open.service
            .checkin(
                &admin,
                &pyn_core::RepoPath::try_from(path.to_string()).unwrap(),
                content,
                base,
                "m".into(),
            )
            .await
            .unwrap()
    };
    put("Source/a.txt", "one", None).await;
    let head = open.service.head_of("main").await.unwrap().unwrap();
    let policy = pyn_core::RepoPath::try_from(".pyn/pyn.toml".to_string()).unwrap();
    let before = open.service.head(&policy).await.unwrap().unwrap().id;
    open.service
        .checkout(&policy, &UserId::new("alice"), Some(before))
        .await
        .unwrap();
    put(
        ".pyn/pyn.toml",
        "[meta]\ndefault = \"shared\"\n",
        Some(before),
    )
    .await;
    let r = send(
        &w.app,
        &alice,
        "PUT",
        "/v1/repos/alice/game/members/bob",
        Some(json!({"role": "reader"})),
    )
    .await;
    assert!(r.status.is_success());
    open.service
        .create_branch(&admin, "topic", Some("main"))
        .await
        .unwrap();
    open.service
        .checkin_on(
            "topic",
            &admin,
            &pyn_core::RepoPath::try_from("Source/t.txt".to_string()).unwrap(),
            open.service.upload_blob(b"t".to_vec()).await.unwrap(),
            pyn_core::FileMode::Regular,
            None,
            "t".into(),
        )
        .await
        .unwrap();
    let pull = open
        .service
        .open_pull(
            &admin,
            pyn_core::service::OpenPull {
                title: "Topic".into(),
                body: String::new(),
                draft: false,
                base: None,
                head: "topic".into(),
            },
        )
        .await
        .unwrap();
    open.service
        .merge_pull(&admin, pull.number, pyn_core::service::MergePull::default())
        .await
        .unwrap();

    let due = w
        .hooks
        .claim_due(
            100,
            Duration::minutes(1),
            chrono::Utc::now() + Duration::hours(1),
        )
        .await
        .unwrap();
    let mut events: Vec<_> = due
        .into_iter()
        .filter(|d| d.subscription.id == made.webhook.id)
        .map(|d| {
            (
                d.event.id,
                serde_json::from_str::<api::Event>(&d.event.payload).unwrap(),
            )
        })
        .collect();
    events.sort_by_key(|(id, _)| *id);
    let data: Vec<_> = events.into_iter().map(|(_, e)| e.data).collect();

    let api::EventData::RevisionCreated(first) = &data[0] else {
        panic!("{data:?}")
    };
    assert_eq!(
        (first.branch.as_str(), first.kind, first.actor.as_str()),
        ("main", api::RevisionKind::Checkin, "alice")
    );
    assert!(first.previous.as_ref().is_some_and(|p| *p != first.head));
    assert_eq!(first.head, head.to_string());
    assert_eq!(first.repo, "game");
    assert!(data.iter().any(
        |d| matches!(d, api::EventData::PolicyChanged(p) if p.actor == "alice" && p.revision == Some(before.0 + 1))
    ));
    assert!(
        data.iter()
            .any(|d| matches!(d, api::EventData::MemberChanged(m)
        if m.change == "member_added" && m.actor == "alice" && m.detail.contains("bob")))
    );
    assert!(data.iter().any(|d| matches!(d, api::EventData::BranchCreated(b)
        if b.branch == "topic" && b.previous_name.is_none() && b.head.is_some() && b.actor == "alice")));
    assert!(data.iter().any(|d| matches!(d, api::EventData::PullOpened(p)
        if p.number == 1 && p.title == "Topic" && p.base == "main" && p.head == "topic" && p.merge_commit.is_none())));
    assert!(
        data.iter()
            .any(|d| matches!(d, api::EventData::PullMerged(p)
        if p.number == 1 && p.merge_commit.is_some() && p.actor == "alice" && p.author == "alice"))
    );
}
